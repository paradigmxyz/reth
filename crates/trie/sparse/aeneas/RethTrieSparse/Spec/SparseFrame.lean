import RethTrieSparse.Spec.SparseView

/-! # Framing sparse images and owning blinded slots -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The child at dense position `d` of a physical branch. -/
def Uses (n : Node) (d : Nat) (c : Child) : Prop :=
  ∃ B, n = .Branch B ∧ (childrenOf B)[d]? = some c

def RefAt (a : Arena) (i d : Nat) (c : Child) : Prop :=
  ∃ n, nodesView a i = some n ∧ Uses n d c

/-- Consuming a side-table handle must not invalidate a second branch or a second slot. -/
def PrivateRefs (a : Arena) : Prop :=
  ∀ i j d k c, TAG ≤ c.val → RefAt a i d c → RefAt a j k c → i = j ∧ d = k

structure Sound (a : Arena) (σ : Image) : Prop where
  wf : Wf a
  real : Realizes a σ
  own : PrivateRefs a

/-- All old occupied indices still exist, with the same images, and the ones used as
physical branches are still branches. -/
structure Supports (a : Arena) (σ : Image) (b : Arena) (τ : Image) : Prop where
  occ : ∀ i n, nodesView a i = some n → (∃ m, nodesView b i = some m) ∧ τ i = σ i
  branch : ∀ i B, nodesView a i = some (.Branch B) → ∃ B', nodesView b i = some (.Branch B')

structure Grows (a : Arena) (σ : Image) (b : Arena) (τ : Image) : Prop where
  nodes : ∀ i n, nodesView a i = some n → nodesView b i = some n ∧ τ i = σ i
  blind : BlindedLe a b

theorem Grows.refl (a : Arena) (σ : Image) : Grows a σ a σ :=
  ⟨fun _ _ h => ⟨h, rfl⟩, fun _ _ h => h⟩

theorem Grows.trans {a σ b τ z ρ} (h : Grows a σ b τ) (h' : Grows b τ z ρ) : Grows a σ z ρ := by
  refine ⟨?_, fun i r hr => h'.blind i r (h.blind i r hr)⟩
  intro i n hn
  obtain ⟨ho, he⟩ := h.nodes _ _ hn
  obtain ⟨ho', he'⟩ := h'.nodes _ _ ho
  exact ⟨ho', he'.trans he⟩

theorem Grows.supports {a σ b τ} (h : Grows a σ b τ) : Supports a σ b τ :=
  ⟨fun _ _ hn => ⟨⟨_, (h.nodes _ _ hn).1⟩, (h.nodes _ _ hn).2⟩, fun _ _ hn => ⟨_, (h.nodes _ _ hn).1⟩⟩

theorem Slots.map {B B' ts R R'} (h : Slots B ts R) (hm : maskOf B' = maskOf B)
    (hl : (childrenOf B').length = (childrenOf B).length)
    (f : ∀ d c t, (childrenOf B)[d]? = some c → R d c t →
      ∃ c', (childrenOf B')[d]? = some c' ∧ R' d c' t) : Slots B' ts R' := by
  refine ⟨h.len, by rw [hl, hm, h.dense], ?_, fun i hi hb => h.absent i hi (hm ▸ hb)⟩
  intro i hi hb
  rw [hm] at hb ⊢
  obtain ⟨c, t, hc, ht, he⟩ := h.atBit _ hi hb
  obtain ⟨c', hc', he'⟩ := f _ _ _ hc he
  exact ⟨c', t, hc', ht, he'⟩

theorem Target.transfer {a σ b τ c t} (h : Target a σ c t) (hs : Supports a σ b τ)
    (hb : TAG ≤ c.val → ∀ r, blindedView a (c.val - TAG) = some r →
      blindedView b (c.val - TAG) = some r) : Target b τ c t := by
  unfold Target at *
  split_ifs at h ⊢
  · obtain ⟨r, hr, ht⟩ := h
    exact ⟨_, hb (by assumption) _ hr, ht⟩
  · obtain ⟨⟨_, hn⟩, he, ht⟩ := h
    obtain ⟨hn', he'⟩ := hs.occ _ _ hn
    exact ⟨hn', he'.trans he, ht⟩

theorem NodeImage.transfer {a σ b τ n t} (h : NodeImage a σ n t) (hs : Supports a σ b τ)
    (hb : ∀ d c, Uses n d c → TAG ≤ c.val → ∀ r, blindedView a (c.val - TAG) = some r →
      blindedView b (c.val - TAG) = some r) : NodeImage b τ n t := by
  cases h with
  | empty => exact .empty _
  | leaf _ _ _ hv => exact .leaf _ _ _ hv
  | blinded _ _ _ hk hr => exact .blinded _ _ _ hk hr
  | ext _ _ _ hk ho =>
    obtain ⟨_, hn⟩ := ho
    rw [← (hs.occ _ _ hn).2]
    exact .ext _ _ _ hk (hs.branch _ _ hn)
  | branch hh =>
    refine .branch (hh.map rfl rfl ?_)
    exact fun d c _ hc ht => ⟨c, hc, ht.transfer hs (hb d c ⟨_, rfl, hc⟩)⟩

theorem NodeImage.frame {a σ b τ n t} (h : NodeImage a σ n t) (hs : Supports a σ b τ)
    (hb : BlindedLe a b) : NodeImage b τ n t :=
  h.transfer hs (fun _ _ _ _ => hb _)

theorem Realizes.live {a σ i d c} (h : Realizes a σ) (hu : RefAt a i d c) (hb : TAG ≤ c.val) :
    ∃ r, blindedView a (c.val - TAG) = some r := by
  obtain ⟨_, hn, B, rfl, hc⟩ := hu
  have hi := (h _ _ hn).1
  generalize σ i = t at hi
  cases hi with
  | branch hh =>
    obtain ⟨_, ht⟩ := hh.child hc
    rw [Target, ite_eq_left hb] at ht
    obtain ⟨_, hr, -⟩ := ht
    exact ⟨_, hr⟩

theorem Uses.erase_eq {n n' d c} (h : Uses n d c) (he : erase n' = erase n) : Uses n' d c := by
  obtain ⟨B, rfl, hc⟩ := h
  cases n' <;> try contradiction
  exact ⟨_, rfl, by simpa only [childrenOf, (erase_branch he).1] using hc⟩

theorem NodeImage.erase_eq {a σ n n' t} (h : NodeImage a σ n t) (he : erase n' = erase n) :
    NodeImage a σ n' t := by
  cases h with
  | empty => cases n' <;> first | exact .empty _ | contradiction
  | leaf _ _ _ hv =>
    cases n' <;> try contradiction
    simp only [erase, arena.nodes.ArenaSparseNode.Leaf.injEq, true_and] at he
    rcases he with ⟨rfl, rfl⟩
    exact .leaf _ _ _ hv
  | blinded _ _ _ hk hr =>
    cases n' <;> try contradiction
    simp only [erase, arena.nodes.ArenaSparseNode.Extension.injEq, and_true] at he
    rcases he with ⟨rfl, rfl⟩
    exact .blinded _ _ _ hk hr
  | ext _ _ _ hk ho =>
    cases n' <;> try contradiction
    simp only [erase, arena.nodes.ArenaSparseNode.Extension.injEq, and_true] at he
    rcases he with ⟨rfl, rfl⟩
    exact .ext _ _ _ hk ho
  | branch hh =>
    cases n' <;> try contradiction
    obtain ⟨hc, hm⟩ := erase_branch he
    exact .branch (hh.map (by simp [maskOf, hm]) (by simp [childrenOf, hc])
      (fun _ _ _ h h' => ⟨_, by simpa only [childrenOf, hc] using h, h'⟩))

theorem SameShape.supports {a b} (hs : SameShape a b) (σ : Image) : Supports a σ b σ := by
  refine ⟨?_, ?_⟩
  · intro i n hn
    obtain ⟨_, h, -⟩ := hs.symm.nodesView_some hn
    exact ⟨⟨_, h⟩, rfl⟩
  · intro i B hn
    obtain ⟨m, h, he⟩ := hs.symm.nodesView_some hn
    cases m <;> try contradiction
    exact ⟨_, h⟩

theorem RefAt.same {a b i d c} (h : RefAt a i d c) (hs : SameShape a b) : RefAt b i d c := by
  obtain ⟨_, hn, hu⟩ := h
  obtain ⟨_, hn', he⟩ := hs.symm.nodesView_some hn
  exact ⟨_, hn', hu.erase_eq he.symm⟩

theorem Sound.same {a b σ} (h : Sound a σ) (hs : SameShape a b)
    (fits : ∀ i n, nodesView b i = some n → StateFits n (σ i)) : Sound b σ := by
  refine ⟨hs.wf h.wf, ?_, fun _ _ _ _ _ ht h1 h2 => h.own _ _ _ _ _ ht (h1.same hs.symm) (h2.same hs.symm)⟩
  intro i n hn
  obtain ⟨m, hm, he⟩ := hs.nodesView_some hn
  exact ⟨((h.real _ _ hm).1.erase_eq he).frame (hs.supports σ) (by rw [BlindedLe, hs.blindedView_eq]; simp),
    fits i n hn⟩

theorem StackMoves.sound {a b st st' σ} (h : StackMoves a st b st') (ha : Sound a σ) : Sound b σ := by
  induction h with
  | start => exact ha
  | descend _ _ ih => exact ih
  | @pop b b' es e m _ hm shape clean mark ih =>
    refine ih.same shape ?_
    intro i n hn r ep hs
    cases hd : isDirtyB m with
    | false => rw [clean hd] at hn; exact (ih.real _ _ hn).2 _ _ hs
    | true =>
      obtain ⟨p, pn, j, B, -, -, hj, -, -, hv⟩ := mark hd
      rw [hv, popMark] at hn
      by_cases he : i = j.val
      · rw [he, Function.update_self] at hn
        cases hn; simp [stateOf, withState] at hs
      rw [Function.update_of_ne he] at hn
      by_cases hp : i = p.index.val
      · rw [hp, Function.update_self] at hn
        cases hn
        rcases branchIdxOf_kind hj with ⟨_, rfl⟩ | ⟨_, _, _, rfl⟩ <;> simp [withState, stateOf] at hs
      rw [Function.update_of_ne hp] at hn
      exact (ih.real _ _ hn).2 _ _ hs


theorem RefAt.of_nodes {a b : Arena} {i d c} (h : RefAt b i d c)
    (hv : nodesView b i = nodesView a i) : RefAt a i d c := by
  obtain ⟨n, hn, hu⟩ := h
  exact ⟨n, hv ▸ hn, hu⟩

theorem Sound.table {a b σ} (h : Sound a σ) (hw : Wf b) (hv : nodesView b = nodesView a)
    (hb : ∀ i d c, RefAt a i d c → TAG ≤ c.val → ∀ r, blindedView a (c.val - TAG) = some r →
      blindedView b (c.val - TAG) = some r) : Sound b σ := by
  have hs : Supports a σ b σ :=
    ⟨fun _ _ hn => ⟨⟨_, by rwa [hv]⟩, rfl⟩, fun _ _ hn => ⟨_, by rwa [hv]⟩⟩
  refine ⟨hw, ?_, fun _ _ _ _ _ ht h1 h2 =>
    h.own _ _ _ _ _ ht (h1.of_nodes (by rw [hv])) (h2.of_nodes (by rw [hv]))⟩
  intro i n hn
  rw [hv] at hn
  obtain ⟨hi, hf⟩ := h.real _ _ hn
  exact ⟨hi.transfer hs (fun d c hu => hb i d c ⟨_, hn, hu⟩), hf⟩

theorem Sound.extendTable {a b σ} (h : Sound a σ) (hw : Wf b) (hv : nodesView b = nodesView a)
    (hb : BlindedLe a b) : Sound b σ :=
  h.table hw hv (fun _ _ _ _ _ => hb _)

theorem Sound.release {a σ c r} (h : Sound a σ) (ht : TAG ≤ c.val)
    (hr : blindedView a (c.val - TAG) = some r) (unused : ∀ i d, ¬ RefAt a i d c) :
    ∃ b, arena.node_arena.NodeArena.take_blinded a c = ok (r, b) ∧ Sound b σ ∧ nodesView b = nodesView a ∧
      b.nodes = a.nodes ∧ b.blinded.val.length = a.blinded.val.length := by
  obtain ⟨b, he, hw, hb, hv, hn, hl⟩ := take_blinded_sizes a c r h.wf ht hr
  refine ⟨b, he, h.table hw hv ?_, hv, hn, hl⟩
  intro i d x hx hh _ hget
  have hne : x.val - TAG ≠ c.val - TAG := by
    intro h0
    have heq : x = c := by scalar_tac
    exact unused _ _ (heq ▸ hx)
  rw [hb, Function.update_of_ne hne, hget]

/-- A new node's handles are pairwise distinct and currently unowned. -/
def FreshRefs (a : Arena) (n : Node) : Prop :=
  ∀ d c, Uses n d c → TAG ≤ c.val →
    (∀ k, Uses n k c → d = k) ∧ ∀ i k, ¬ RefAt a i k c

theorem FreshRefs.erase_eq {a n m} (h : FreshRefs a n) (he : erase m = erase n) : FreshRefs a m := by
  intro d c hd ht
  obtain ⟨hu, hf⟩ := h _ _ (hd.erase_eq he.symm) ht
  exact ⟨fun k hk => hu _ (hk.erase_eq he.symm), hf⟩

theorem PrivateRefs.allocate {a b n i} (h : PrivateRefs a) (hf : FreshRefs a n)
    (hv : nodesView b = Function.update (nodesView a) i (some n)) : PrivateRefs b := by
  have old : ∀ j d c, RefAt b j d c → (j = i ∧ Uses n d c) ∨ RefAt a j d c := by
    intro j d c hj
    by_cases hji : j = i
    · obtain ⟨m, hm, hu⟩ := hj
      rw [hji, hv, Function.update_self] at hm
      cases hm; exact .inl ⟨hji, hu⟩
    · exact .inr (hj.of_nodes (by rw [hv, Function.update_of_ne hji]))
  intro j k d e c ht hj hk
  rcases old _ _ _ hj with ⟨rfl, hd⟩ | hd <;> rcases old _ _ _ hk with ⟨rfl, he⟩ | he
  · exact ⟨rfl, (hf _ _ hd ht).1 _ he⟩
  · exact absurd he ((hf _ _ hd ht).2 _ _)
  · exact absurd hd ((hf _ _ he ht).2 _ _)
  · exact h _ _ _ _ _ ht hd he

theorem NodeImage.occupied {a σ n t} (h : NodeImage a σ n t) : isFree n = false := by
  cases h <;> rfl

theorem Sound.allocate {a σ n t} (h : Sound a σ) (hi : NodeImage a σ n t)
    (hf : FreshRefs a n) (hc : StateFits n t) (cap : a.nodes.val.length < TAG) :
    ∃ j b τ, arena.node_arena.NodeArena.insert a n = ok (j, b) ∧ Sound b τ ∧ Grows a σ b τ ∧
      nodesView a j.val = none ∧ nodesView b j.val = some n ∧ τ j.val = t ∧ j.val < TAG ∧
      b.nodes.val.length ≤ a.nodes.val.length + 1 ∧ b.blinded = a.blinded := by
  obtain ⟨j, b, he, hw, hj, ho, hv, hb⟩ := insert_spec a n h.wf hi.occupied (.inr cap)
  obtain ⟨hl, hs⟩ := insert_sizes a h.wf n _ _ he
  let τ := Function.update σ j.val t
  have hg : Grows a σ b τ := by
    refine ⟨?_, by rw [BlindedLe, hb]; simp⟩
    intro i m hm
    have hne : i ≠ j.val := by rintro rfl; rw [ho] at hm; contradiction
    exact ⟨by rw [hv, Function.update_of_ne hne, hm], Function.update_of_ne hne _ _⟩
  refine ⟨j, b, τ, he, ⟨hw, ?_, h.own.allocate hf hv⟩, hg, ho, by rw [hv, Function.update_self],
    Function.update_self _ _ _, hj, hl, hs⟩
  intro i m hm
  by_cases hji : i = j.val
  · rw [hv, hji, Function.update_self] at hm
    cases hm
    rw [hji, show τ j.val = t from Function.update_self _ _ _]
    exact ⟨hi.frame hg.supports hg.blind, hc⟩
  · rw [hv, Function.update_of_ne hji] at hm
    rw [(hg.nodes _ _ hm).2]
    exact ⟨(h.real _ _ hm).1.frame hg.supports hg.blind, (h.real _ _ hm).2⟩

end reth_trie_sparse.spec
