import RethTrieSparse.Spec.Decode

/-! # Opening a blinded edge keeps the cursor path and all completed subtrees -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Local description of an in-place edge change. Old branch slots containing
revealed indices are preserved. No new side-table handle is introduced. -/
structure Fills (n m : Node) : Prop where
  key : shortKeyOf m = shortKeyOf n
  idx : ∀ i j, branchIdxOf n i = some j → branchIdxOf m i = some j
  keep : ∀ B, n = .Branch B → ∃ B', m = .Branch B' ∧ maskOf B' = maskOf B ∧
    ∀ (d : Nat) (c : Child), (childrenOf B)[d]? = some c → c.val < TAG → (childrenOf B')[d]? = some c
  handle : ∀ d c, Uses m d c → TAG ≤ c.val → Uses n d c

theorem Fills.refl (n : Node) : Fills n n :=
  ⟨rfl, fun _ _ h => h, fun B he => ⟨B, he, rfl, fun _ _ h _ => h⟩, fun _ _ h _ => h⟩

theorem Fills.ext (k r s j) : Fills (.Extension k (.Blinded r) s) (.Extension k (.Revealed j) s) := by
  constructor <;> simp [shortKeyOf, branchIdxOf, Uses]

theorem Fills.branch {B : BranchData} {d : Nat} {c j : Child} {cs : ChildVec}
    (hd : (childrenOf B)[d]? = some c) (ht : TAG ≤ c.val) (hj : j.val < TAG)
    (hs : cs.items.val = (childrenOf B).set d j) :
    Fills (.Branch B) (.Branch { B with children := cs }) := by
  refine ⟨rfl, fun _ _ h => h, ?_, ?_⟩
  · intro B' he; cases he
    refine ⟨_, rfl, rfl, ?_⟩
    intro k x hx hl
    have hne : d ≠ k := by
      rintro rfl
      rw [hd] at hx; cases hx; omega
    change cs.items.val[k]? = _
    rw [hs, List.getElem?_set_ne hne, hx]
  · rintro k x ⟨B', he, hx⟩ hl
    cases he
    change cs.items.val[k]? = _ at hx
    rw [hs] at hx
    by_cases hne : d = k
    · subst k
      rw [List.getElem?_set_self (List.getElem?_eq_some_iff.mp hd).1] at hx
      cases hx; omega
    · rw [List.getElem?_set_ne hne] at hx
      exact ⟨B, rfl, hx⟩

/-- A reveal may fill an old slot but never moves an already revealed edge. -/
structure Opens (a : Arena) (σ : Image) (b : Arena) (τ : Image) : Prop extends Supports a σ b τ where
  node : ∀ i n, nodesView a i = some n → ∃ m, nodesView b i = some m ∧ Fills n m

theorem Grows.opens {a σ b τ} (h : Grows a σ b τ) : Opens a σ b τ := by
  exact ⟨h.supports, fun _ _ hn => ⟨_, (h.nodes _ _ hn).1, .refl _⟩⟩

theorem Opens.same {a b} (hs : SameShape a b) (σ : Image) : Opens a σ b σ := by
  refine ⟨hs.supports _, ?_⟩
  intro i n hn
  obtain ⟨m, hm, he⟩ := hs.symm.nodesView_some hn
  refine ⟨m, hm, (erase_shortKeyOf he).symm, fun _ _ hn => by rwa [← erase_branchIdxOf he], ?_,
    fun _ _ h _ => h.erase_eq he⟩
  rintro B rfl
  cases m <;> try contradiction
  obtain ⟨hc, hmask⟩ := erase_branch he
  exact ⟨_, rfl, by simp [maskOf, hmask], fun _ _ h _ => by simpa only [childrenOf, hc] using h⟩

theorem Opens.nodes {a b : Arena} (hv : nodesView b = nodesView a) (σ : Image) : Opens a σ b σ :=
  ⟨⟨fun _ _ hn => ⟨⟨_, by rwa [hv]⟩, rfl⟩, fun _ _ hn => ⟨_, by rwa [hv]⟩⟩,
    fun _ _ hn => ⟨_, by rwa [hv], .refl _⟩⟩

theorem Opens.link {a σ b τ} (h : Opens a σ b τ) (P) (e f) : SLink a P e f → SLink b P e f := by
  have hh := h.node
  rintro ⟨nod, j, B, x, hnod, hj, hB, hp, hx, ht, hd, hl, hy⟩
  obtain ⟨nod', hn', hnf⟩ := hh _ _ hnod
  obtain ⟨_, hB', hbf⟩ := hh _ _ hB
  obtain ⟨B', rfl, hm, hold⟩ := hbf.keep _ rfl
  exact ⟨nod', j, B', x, hn', hnf.idx _ _ hj, hB', by rwa [hnf.key], by rwa [hnf.key],
      by rwa [hm], by rw [hm]; exact hold _ _ hd hl, hl, by rwa [hnf.key]⟩


theorem Opens.trans {a σ b τ z ρ} (h : Opens a σ b τ) (g : Opens b τ z ρ) : Opens a σ z ρ := by
  refine ⟨⟨?_, ?_⟩, ?_⟩
  · intro i n hn
    obtain ⟨⟨m, hm⟩, he⟩ := h.occ _ _ hn
    obtain ⟨ho, he'⟩ := g.occ _ _ hm
    exact ⟨ho, he'.trans he⟩
  · intro i B hb
    obtain ⟨_, hx⟩ := h.branch _ _ hb
    exact g.branch _ _ hx
  · intro i n hn
    obtain ⟨m, hm, hf⟩ := h.node _ _ hn
    obtain ⟨z, hz, hg⟩ := g.node _ _ hm
    refine ⟨_, hz, hg.key.trans hf.key, fun i j hh => hg.idx _ _ (hf.idx i j hh), ?_,
      fun d c hu ht => hf.handle _ _ (hg.handle d c hu ht) ht⟩
    rintro B rfl
    obtain ⟨B', e1, h1, k1⟩ := hf.keep _ rfl
    obtain ⟨B'', e2, h2, k2⟩ := hg.keep _ e1
    exact ⟨_, e2, h2.trans h1, fun d c hx ht => k2 _ _ (k1 d c hx ht) ht⟩

theorem Opens.chain {a σ b τ} (h : Opens a σ b τ) {P} :
    ∀ {es}, SChain a P es → SChain b P es
  | [], _ | [_], _ => trivial
  | _ :: _ :: _, hc => ⟨h.link _ _ _ hc.1, h.chain hc.2⟩

theorem Opens.stack {a σ b τ} (h : Opens a σ b τ) {root base P st} (hi : SInv a root base P st) :
    SInv b root base P st := by
  refine ⟨h.chain hi.chain, hi.bottom, hi.base_le, ?_⟩
  intro e he
  obtain ⟨_, hn⟩ := hi.occ _ he
  exact (h.occ _ _ hn).1

theorem Sound.fill {a b σ i n m} (h : Sound a σ) (hw : Wf b)
    (hn : nodesView a i = some n) (hv : nodesView b = Function.update (nodesView a) i (some m))
    (hb : blindedView b = blindedView a) (hf : Fills n m) (hi : NodeImage a σ m (σ i))
    (hc : StateFits m (σ i)) : Sound b σ ∧ Opens a σ b σ := by
  have hh : ∀ j x, nodesView a j = some x → ∃ y, nodesView b j = some y ∧ Fills x y := by
    intro j x hx
    rw [hv]
    by_cases hji : j = i
    · subst j
      rw [hn] at hx
      cases hx
      exact ⟨m, Function.update_self _ _ _, hf⟩
    · exact ⟨x, by rwa [Function.update_of_ne hji], .refl x⟩
  have refs : ∀ j k (c : Child), TAG ≤ c.val → RefAt b j k c → RefAt a j k c := by
    rintro j k c ht ⟨x, hx, hu⟩
    rw [hv] at hx
    by_cases hji : j = i
    · subst j
      rw [Function.update_self] at hx; cases hx
      exact ⟨_, hn, hf.handle _ _ hu ht⟩
    · exact ⟨_, by rwa [Function.update_of_ne hji] at hx, hu⟩
  have hs : Supports a σ b σ := by
    constructor
    · intro j x hx
      obtain ⟨_, hy, -⟩ := hh _ _ hx
      exact ⟨⟨_, hy⟩, rfl⟩
    · intro j B hB
      obtain ⟨_, hy, hxy⟩ := hh _ _ hB
      obtain ⟨_, rfl, -⟩ := hxy.keep _ rfl
      exact ⟨_, hy⟩
  refine ⟨⟨hw, ?_, fun _ _ _ _ _ ht h1 h2 => h.own _ _ _ _ _ ht (refs _ _ _ ht h1) (refs _ _ _ ht h2)⟩,
    hs, hh⟩
  · intro j x hx
    have hb' : BlindedLe a b := by rw [BlindedLe, hb]; simp
    rw [hv] at hx
    by_cases hji : j = i
    · subst j; rw [Function.update_self] at hx; cases hx
      exact ⟨hi.frame hs hb', hc⟩
    · rw [Function.update_of_ne hji] at hx
      exact ⟨(h.real _ _ hx).1.frame hs hb', (h.real _ _ hx).2⟩

theorem Realizes.branch {a σ i B} (h : Realizes a σ) (hb : nodesView a i = some (.Branch B)) :
    ∃ ts, σ i = .branch ts ∧ BranchImage a σ B ts := by
  have hi := (h _ _ hb).1
  generalize σ i = t at hi ⊢
  cases hi with | branch hh => exact ⟨_, rfl, hh⟩

theorem Realizes.ext {a σ i k j s} (h : Realizes a σ)
    (hn : nodesView a i = some (.Extension k (.Revealed j) s)) : σ i = .ext k.nibbles (σ j.val) := by
  have hi := (h _ _ hn).1
  generalize σ i = t at hi ⊢
  cases hi; rfl

theorem Realizes.blind {a σ i k r s} (h : Realizes a σ)
    (hn : nodesView a i = some (.Extension k (.Blinded r) s)) :
    ∃ t, σ i = .ext k.nibbles t ∧ MatchesRef r t := by
  have hi := (h _ _ hn).1
  generalize σ i = t at hi ⊢
  cases hi with | blinded _ _ _ _ hr => exact ⟨_, rfl, hr⟩

theorem Slots.replace {B ts R} (h : Slots B ts R) {x : Fin 16} {z : Child} {t : ATrie} {cs : ChildVec}
    (ht : ts[x.val]? = some t) (hb : (maskOf B).testBit x.val = true)
    (hz : R (rank (maskOf B) x.val) z t) (hs : cs.items.val = (childrenOf B).set (rank (maskOf B) x.val) z) :
    Slots { B with children := cs } ts R := by
  refine ⟨h.len, ?_, ?_, h.absent⟩
  · change cs.items.val.length = (setBits (maskOf B)).length
    rw [hs, List.length_set, h.dense]
  intro i hi hi'
  change (maskOf B).testBit i = true at hi'
  change ∃ c t', cs.items.val[rank (maskOf B) i]? = some c ∧ _ ∧ R (rank (maskOf B) i) c t'
  rw [hs]
  by_cases hx : i = x.val
  · subst i
    have hr : rank (maskOf B) x.val < (childrenOf B).length := by
      rw [h.dense]; exact rank_lt_of_testBit x.isLt hb
    exact ⟨z, t, List.getElem?_set_self hr, ht, hz⟩
  · have hne : rank (maskOf B) x.val ≠ rank (maskOf B) i := by
      intro he
      have hi0 := setBits_get_rank hi hi'
      rw [← he, setBits_get_rank x.isLt hb] at hi0
      exact hx (Option.some.inj hi0.symm)
    simp only [List.getElem?_set_ne hne]
    exact h.atBit _ hi hi'

theorem Sound.redirect {a σ b j B ts} {x : Fin 16} {c z : Child} {cs : ChildVec} {t : ATrie}
    (h : Sound a σ) (hB : nodesView a j = some (.Branch B)) (he : σ j = .branch ts)
    (hd : (childrenOf B)[rank (maskOf B) x.val]? = some c) (ht : TAG ≤ c.val)
    (hb : (maskOf B).testBit x.val = true) (hx : ts[x.val]? = some t)
    (hz : Target a σ z t) (hl : z.val < TAG)
    (hs : cs.items.val = (childrenOf B).set (rank (maskOf B) x.val) z)
    (hw : Wf b) (hv : nodesView b = Function.update (nodesView a) j (some (.Branch { B with children := cs })))
    (hbl : blindedView b = blindedView a) : Sound b σ ∧ Opens a σ b σ ∧ ∀ i d, ¬ RefAt b i d c := by
  obtain ⟨_, hex, hslots⟩ := h.real.branch hB
  rw [he] at hex; cases hex
  have hf := Fills.branch hd ht hl hs
  obtain ⟨hsound, hopen⟩ := h.fill hw hB hv hbl hf
    (by rw [he]; exact .branch (hslots.replace hx hb hz hs)) (h.real _ _ hB).2
  refine ⟨hsound, hopen, ?_⟩
  rintro i d ⟨n, hn, hu⟩
  have hu' : RefAt a i d c := by
    rw [hv] at hn
    by_cases hi : i = j
    · subst i; rw [Function.update_self] at hn; cases hn
      exact ⟨_, hB, hf.handle _ _ hu ht⟩
    · rw [Function.update_of_ne hi] at hn; exact ⟨_, hn, hu⟩
  obtain ⟨rfl, rfl⟩ := h.own _ _ _ _ _ ht hu' ⟨_, hB, B, rfl, hd⟩
  rw [hv, Function.update_self] at hn; cases hn
  obtain ⟨_, e, hget⟩ := hu
  cases e
  change cs.items.val[_]? = some c at hget
  rw [hs, List.getElem?_set_self (List.getElem?_eq_some_iff.mp hd).1] at hget
  cases hget; omega

theorem state_mut_revealed {a σ n t} (hi : NodeImage a σ n t) (hst : stateOf n = some .Revealed) :
    arena.nodes.ArenaSparseNode.state_mut n = ok (.Revealed, withState n) := by
  cases hi <;> simp [stateOf] at hst <;> simp [arena.nodes.ArenaSparseNode.state_mut, hst] <;> rfl

theorem NodeImage.with_state {a σ n t} (h : NodeImage a σ n t) (s : State) :
    erase (withState n s) = erase n ∧ stateOf (withState n s) = some s := by
  cases h <;> exact ⟨rfl, rfl⟩

theorem fits_cached {n t r ep} (hs : stateOf n = some (.Cached r ep)) (hr : MatchesRef r t) :
    StateFits n t := by
  intro _ _ hc
  rw [hs] at hc; cases hc
  exact hr.cached

/-- The decoder installs the proved node and copies the reference from the hidden edge
into its cache. No old occupied index or live handle changes at this point. -/
theorem Built.install {a σ t n b τ r} (h : Built a σ t n b τ) (hr : MatchesRef r t)
    (cap : a.nodes.val.length + 2 ≤ TAG) (ep : traits.TrieNodeEpoch) :
    ∃ (z : Idx) (u : Arena) (back : State → Arena) (ρ : Image),
      arena.node_arena.NodeArena.insert b n = ok (z, u) ∧ arena.node_state_mut u z = ok (.Revealed, back) ∧
      let v := back (.Cached r ep)
      Sound v ρ ∧ Grows a σ v ρ ∧ Retains a v ∧ Unlinked a v z.val ∧
        z.val < TAG ∧ nodesView v z.val = some (withState n (.Cached r ep)) ∧ ρ z.val = t ∧
        v.nodes.val.length ≤ a.nodes.val.length + 2 ∧ v.blinded.val.length ≤ a.blinded.val.length + 16 := by
  obtain ⟨z, u, ρ, he, hu, hg, hnone, hn, ht, hlt, hl, hbl⟩ :=
    h.sound.allocate h.image h.fresh (.revealed h.state _) (by have := h.size; omega)
  obtain ⟨back, hbk, hpost⟩ := index_mut_spec u z _ hn
  let m := withState n (.Cached r ep)
  obtain ⟨her, hst⟩ := h.image.with_state (.Cached r ep)
  have hshape := index_mut_sameShape u z hn hbk m her
  obtain ⟨_, hv, _⟩ := hpost m (h.image.erase_eq her).occupied hu.wf
  have hres : arena.node_state_mut u z = ok (.Revealed, fun s => back (withState n s)) := by
    simp [arena.node_state_mut, hbk, state_mut_revealed h.image h.state]
  have hs : Sound (back m) ρ := by
    apply hu.same hshape
    intro i x hx
    rw [hv] at hx
    by_cases hi : i = z.val
    · rw [hi, Function.update_self] at hx; cases hx; rw [hi, ht]; exact fits_cached hst hr
    · rw [Function.update_of_ne hi] at hx; exact (hu.real _ _ hx).2
  have hview := insert_view h.sound.wf h.image.occupied (by have := h.size; omega) he
  rw [hview, Function.update_idem] at hv
  obtain ⟨keep, free⟩ := (h.loose.erase_eq her).place h.sound.real.seek hs hnone hv
  refine ⟨z, u, _, ρ, he, hres, hs, ⟨?_, ?_⟩, keep, free, hlt,
    by rw [hv, Function.update_self], ht, ?_, ?_⟩
  · intro i x hx
    have hi : i ≠ z.val := by
      rintro rfl
      rw [(h.grows.nodes _ _ hx).1] at hnone; contradiction
    change nodesView (back m) i = _ ∧ _
    rw [hv, Function.update_of_ne hi]
    exact ⟨(h.grows.nodes _ _ hx).1, ((h.grows.trans hg).nodes _ _ hx).2⟩
  · intro i s hs
    rw [hshape.blindedView_eq]
    exact (h.grows.trans hg).blind _ _ hs
  · rw [hshape.length]
    have := h.size; omega
  · rw [hshape.2.2.1, hbl]; exact h.bound


theorem logical_path (a : Arena) (ac : Cursor) {e n} (hl : ac.stack.val.getLast? = some e)
    (hn : nodesView a e.index.val = some n)
    (hpre : (ac.path.nibbles.drop e.path_len.val).take (shortKeyOf n).length = shortKeyOf n)
    (hle : e.path_len.val + (shortKeyOf n).length ≤ ac.path.nibbles.length)
    (hk : (∃ B, n = .Branch B) ∨ (∃ k c s, n = .Extension k c s)) :
    ∃ p, arena.cursor.ArenaCursor.head_logical_branch_path ac a = ok p ∧
      p.nibbles = ac.path.nibbles.take (e.path_len.val + (shortKeyOf n).length) := by
  obtain ⟨path, hp, hpath⟩ := cursor_head_path_eq ac _ hl (by omega)
  simp only [arena.cursor.ArenaCursor.head_path, head_entry_spec ac _ hl, bind_ok] at hp
  simp only [arena.cursor.ArenaCursor.head_logical_branch_path, head_entry_spec ac _ hl, bind_ok,
    arena.cursor.ArenaCursor.logical_branch_path, hp, index_spec a _ _ hn]
  rcases hk with ⟨B, rfl⟩ | ⟨k, c, s, rfl⟩
  · exact ⟨path, by simp [arena.nodes.ArenaSparseNode.extension_key], hpath⟩
  · simp only [shortKeyOf] at hle hpre ⊢
    have h64 : path.nibbles.length + k.nibbles.length ≤ 64 := by
      rw [hpath, List.length_take]; have := ac.path.length_le; omega
    simp only [arena.nodes.ArenaSparseNode.extension_key, bind_ok, nybbles.nibbles.Nibbles.extend,
      h64, ↓reduceDIte]
    exact ⟨_, rfl, by change path.nibbles ++ k.nibbles = _; rw [List.take_add, hpre, hpath]⟩

theorem path_nibble {p path : nybbles.nibbles.Nibbles} {d : Nat} {x : Fin 16}
    (hp : p.nibbles = path.nibbles.take d) (hx : path.nibbles[d]? = some x) :
    ∃ i, nybbles.nibbles.Nibbles.len p = ok i ∧
      nybbles.nibbles.Nibbles.get_unchecked path i = ok (model.nibbleU8 x) := by
  obtain ⟨hlt, he⟩ := List.getElem?_eq_some_iff.mp hx
  have hv : (⟨BitVec.ofNat _ p.nibbles.length⟩ : Usize).val = d := by
    rw [usize_ofNat_val _ (by have := p.length_le; omega), hp, List.length_take, min_eq_left hlt.le]
  exact ⟨_, rfl, by simp only [nybbles.nibbles.Nibbles.get_unchecked, hv, hlt, ↓reduceDIte, he]⟩

theorem dense_pos {B : BranchData} {x : Fin 16} (hb : (maskOf B).testBit x.val = true) :
    ∃ d, arena.branch_child_idx.BranchChildIdx.new B.state_mask (model.nibbleU8 x) = ok (some d) ∧
      d.val = rank (maskOf B) x.val := by
  have hx : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  obtain ⟨d, hd, he⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hx]; exact x.isLt)
  rw [hx] at he hd
  unfold maskOf at hb
  exact ⟨d, by rw [he, ite_eq_left hb], hd⟩

theorem dense_write (cs : ChildVec) (d : arena.branch_child_idx.BranchChildIdx) (c : Child)
    (h : cs.items.val[d.val]? = some c) :
    ∃ back : Child → ChildVec, smallvec.SmallVec.Insts.CoreOpsIndexIndexMutBranchChildIdxClause0_Item.index_mut
      (Array.Insts.SmallvecArray arena.node_arena.BranchChild 16#usize) cs d = ok (c, back) ∧
      ∀ j, (back j).items.val = cs.items.val.set d.val j := by
  have hx : cs.items[UScalar.cast .Usize d]? = some c := by
    rw [Slice.getElem?_Usize_eq, u8_cast_usize_val]; exact h
  simp only [smallvec.SmallVec.Insts.CoreOpsIndexIndexMutBranchChildIdxClause0_Item.index_mut,
    smallvec.SmallVec.as_mut_slice, bind_ok, uncurry_apply_pair, arena.branch_child_idx.BranchChildIdx.get,
    Slice.index_mut_usize, Slice.index_usize, hx]
  refine ⟨fun j => ⟨cs.items.set (UScalar.cast .Usize d) j⟩, by simp, ?_⟩
  intro j; simp

theorem branch_write {a : Arena} {i j : Idx} {n B} (hn : nodesView a i.val = some n)
    (hj : branchIdxOf n i = some j) (hB : nodesView a j.val = some (.Branch B)) :
    ∃ back, arena.branch_data_mut a i = ok (B, back) ∧ ∀ B', Wf a →
      Wf (back B') ∧ nodesView (back B') = Function.update (nodesView a) j.val (some (.Branch B')) ∧
      blindedView (back B') = blindedView a ∧ (back B').nodes.val.length = a.nodes.val.length ∧
      (back B').blinded = a.blinded := by
  obtain ⟨bk, he, hpost⟩ := index_mut_spec a j _ hB
  refine ⟨fun B' => bk (.Branch B'), ?_, ?_⟩
  · simp [arena.branch_data_mut, branch_idx_spec a i _ hn, hj, core.option.Option.expect, Result.ofOption, he,
      arena.nodes.ArenaSparseNode.branch_mut]
  · intro B' hw
    obtain ⟨hw', hv, hb⟩ := hpost (.Branch B') rfl hw
    exact ⟨hw', hv, hb, index_mut_sizes _ _ _ hB _ _ he _⟩

end reth_trie_sparse.spec
