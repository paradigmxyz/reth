import RethTrieSparse.Spec.SweepFree
import RethTrieSparse.Spec.SweepRewrite

/-! # Sweeping the adopted blinded side table -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

theorem offset_bound {ws : List U64} {n : Nat} (hc : Covers ws n) {i : Nat} (hi : i ≤ ws.length) :
    offset ws i ≤ n := by
  induction i with
  | zero => simp [offset]
  | succ i ih =>
    have hlt : i < ws.length := hi
    have hw := List.getElem?_eq_getElem hlt
    rw [off_next hw]
    by_cases hz : ws[i] = 0#u64
    · have he : rank ws[i].val 64 = 0 := by
        rw [hz]; exact rank_zero_mask _
      rw [he, Nat.add_zero]; exact ih hlt.le
    obtain ⟨k, hk, -, hb, hmax⟩ := leading hz
    have hm := (marked_at hw hk).mpr hb
    have hp := pos_le hm
    rw [pos_word hw hk] at hp
    have := hc _ hm
    rw [← rank_gap (show k + 1 ≤ 64 from hk) (m := ws[i].val) (fun j hj _ => hmax _ hj),
      rank_succ, ite_eq_left hb]
    omega

/-- A relocation fixes every node index, every revealed edge, all masks and states.
Each marked slot still reads the original RLP at its new index. -/
structure Relocated (a b : Arena) (ws : List U64) (f : Nat → Nat) : Prop where
  wf : Wf b
  free : b.free = a.free
  size : b.blinded.val.length ≤ a.blinded.val.length
  nodes : Pass (Rewritten f) a.nodes.val b.nodes.val a.nodes.val.length
  injective : ∀ i j, Marked ws i → Marked ws j → f i = f j → i = j
  table : ∀ i, Marked ws i → blindedView b (f i) = a.blinded.val[i]?

theorem recode_refl (c : Child) : Recode id c c := by
  have h : ∀ n : Nat, if n ≤ c.val then c.val = id (c.val - n) + n else c = c := by
    intro n
    split
    · rename_i hn; exact (Nat.sub_add_cancel hn).symm
    · rfl
  exact h TAG

theorem Rewritten.refl (n : Node) : Rewritten id n n := by
  cases n with
  | Branch B =>
    refine .branch rfl rfl rfl ⟨le_rfl, rfl, ?_⟩
    intro i c he
    exact ⟨c, he, by rw [ite_eq_left (List.getElem?_eq_some_iff.mp he).1]; exact recode_refl _⟩
  | _ => exact .other (by simp)

theorem FreeScan.relocate {a b ws} (h : FreeScan a ws 0 b 0#u64) (hw : Wf a) :
    Relocated a b ws id := by
  refine ⟨h.wf hw, h.free, by rw [h.blind], ?_, fun _ _ _ _ he => he, fun i hi => h.live hi⟩
  rw [h.nodes]
  exact ⟨le_rfl, rfl, fun _ x hx => ⟨x, hx, by rw [ite_eq_left (List.getElem?_eq_some_iff.mp hx).1]; exact .refl _⟩⟩

theorem truncate_spec {T : Type} (v : alloc.vec.Vec T) (n : Usize) (hle : n.val ≤ v.val.length) :
    ∃ u, alloc.vec.Vec.truncate alloc.alloc.Global v n = ok u ∧ u.val = v.val.take n.val ∧
      u.val.length = n.val := by
  unfold alloc.vec.Vec.truncate
  exact ⟨_, rfl, by rw [alloc.vec.Vec.from_val], by simp only [alloc.vec.Vec.from_val, List.length_take, min_eq_left hle]⟩

theorem pass_free {v v' : List Node} {f : Nat → Nat}
    (h : Pass (Rewritten f) v v' v.length) {i : Nat} (hi : v[i]? = some .Free) : v'[i]? = some .Free := by
  obtain ⟨_, hx, hrel⟩ := h.complete hi
  cases hrel; exact hx

theorem compact_blinded_spec (a : Arena) (hw : Wf a) (hfree : a.blinded_free.val = [])
    (ws : Slice U64) (hc : Covers ws.val a.blinded.val.length) (ht : Tracked a ws.val)
    (hlen : ws.val.length * 64 ≤ TAG) :
    arena.node_arena.NodeArena.compact_blinded a ws ⦃ b =>
      Relocated a b ws.val (position ws.val) ∧ b.blinded.val.length = offset ws.val ws.val.length ∧
        b.blinded_free.val = [] ⦄ := by
  unfold arena.node_arena.NodeArena.compact_blinded
  dsimp only
  apply spec_bind (pack_spec a hw ws hc hlen _ rfl)
  rintro ⟨v, os, n⟩ ⟨hpack, ho, hn⟩
  dsimp only at hpack ho hn ⊢
  have hle : n.val ≤ a.blinded.val.length := by rw [hn]; exact offset_bound hc le_rfl
  obtain ⟨u, huv, hu, hul⟩ := truncate_spec v.blinded n (by rw [hpack.len]; exact hle)
  simp only [uncurry_apply_pair, huv, bind_ok, hpack.nodes]
  apply spec_bind (rewrite_nodes a hw ws ht os ho)
  intro nodes hpass
  rw [spec_ok]
  have hempty : v.blinded_free.val = [] := hpack.side ▸ hfree
  refine ⟨⟨?_, hpack.free, hul.le.trans hle, hpass, fun _ _ hs ht => pos_inj hs ht, ?_⟩, hul.trans hn, hempty⟩
  · refine ⟨hpass.len.le.trans hw.nodes_le, (hul.le.trans hle).trans hw.blinded_le,
      ?_, ?_, ?_, ?_⟩
    · change (v.free.val.map (·.val)).Nodup
      rw [hpack.free]; exact hw.free_nodup
    · intro x hx
      exact pass_free hpass (hw.free_slot x (by change x ∈ v.free.val at hx; rwa [hpack.free] at hx))
    · simp [hempty]
    · simp [hempty]
  · intro i hi
    have hpos : position ws.val i < n.val := by rw [hn]; exact pos_bound hi
    have hlook := hpack.live _ hi
    rw [ite_eq_left hpos] at hlook
    have hidx := hc _ hi
    have hp : position ws.val i < v.blinded.val.length := by rw [hpack.len]; omega
    simp only [blindedView, mk_blinded_free, hempty, List.map_nil, List.not_mem_nil, ↓reduceIte, mk_blinded]
    rw [hu, List.getElem?_take_of_lt hpos, List.getElem?_eq_getElem hp, List.getElem?_eq_getElem hidx]
    simpa only [List.getElem!_eq_getElem?_getD, List.getElem?_eq_getElem hp, List.getElem?_eq_getElem hidx,
      Option.getD_some, Option.some.injEq] using hlook


theorem Relocated.original {a b d ws us f} (h : Relocated b d us f)
    (hn : b.nodes = a.nodes) (hf : b.free = a.free)
    (hb : b.blinded.val = a.blinded.val.take b.blinded.val.length)
    (hlen : b.blinded.val.length ≤ a.blinded.val.length)
    (hc : Covers ws b.blinded.val.length) (hm : ∀ i, Marked ws i → Marked us i) :
    Relocated a d ws f := by
  refine ⟨h.wf, h.free.trans hf, h.size.trans hlen, by rw [← hn]; exact h.nodes,
    fun i j hi hj => h.injective i j (hm _ hi) (hm _ hj), ?_⟩
  intro i hi
  rw [h.table i (hm _ hi), hb, List.getElem?_take_of_lt (hc i hi)]

theorem select_sweep (a : Arena) (hw : Wf a) (empty : a.blinded_free.val = [])
    (ws : Slice U64) (stop count : Usize) (hn : stop.val = a.blinded.val.length)
    (hspan : stop.val ≤ ws.val.length * 64 ∧ ws.val.length * 64 < stop.val + 64)
    (hsize : ws.val.length * 64 ≤ TAG) (hc : Covers ws.val a.blinded.val.length) (ht : Tracked a ws.val) :
    (if stop > 0#usize then do
      let quarter ← stop / 4#usize
      if count ≤ quarter then arena.node_arena.NodeArena.compact_blinded a ws
      else arena.node_arena.NodeArena.collect_unmarked a ws stop
     else arena.node_arena.NodeArena.collect_unmarked a ws stop) ⦃ b => ∃ f, Relocated a b ws.val f ⦄ := by
  have noMove : arena.node_arena.NodeArena.collect_unmarked a ws stop ⦃ b => ∃ f, Relocated a b ws.val f ⦄ := by
    apply spec_mono (collect_unmarked_spec a hw empty ws stop hn hspan hsize)
    exact fun _ h => ⟨_, h.relocate hw⟩
  split
  · obtain ⟨q, he, -⟩ := usz_floor stop 4#usize (by simp)
    rw [he, bind_ok]
    split
    · apply spec_mono (compact_blinded_spec a hw empty ws hc ht hsize)
      exact fun _ h => ⟨_, h.1⟩
    · exact noMove
  · exact noMove

/-- **The actual side-table sweep**, including both density branches. Only the
bitmap bounds and marks for all currently used handles are required. -/
theorem sweep_blinded_spec (a : Arena) (hw : Wf a) (m : Marks)
    (hlen : m.words.val.length * 64 ≤ TAG) (hc : Covers m.words.val a.blinded.val.length)
    (ht : Tracked a m.words.val) :
    arena.node_arena.NodeArena.sweep_blinded a m ⦃ b => ∃ f, Relocated a b m.words.val f ⦄ := by
  unfold arena.node_arena.NodeArena.sweep_blinded
  dsimp only
  apply spec_bind (trim_words m.words)
  intro i htrim
  obtain ⟨stop, he, limit⟩ := last_mark m.words i _ hlen htrim hc
  obtain ⟨v, hv, htake, hvl⟩ := truncate_spec a.blinded stop limit.le
  obtain ⟨ws, hslice, hws, hlw⟩ := word_slice m.words i htrim.1
  have heq : ∀ s, Marked ws.val s ↔ Marked m.words.val s := by rw [hws]; exact htrim.take
  have hsize : ws.val.length * 64 ≤ TAG := by have := htrim.1; omega
  let b := arena.node_arena.NodeArena.mk a.nodes a.free v (alloc.vec.Vec.new U32)
  have hbl : b.blinded.val.length = stop.val := hvl
  have hb : Wf b := by
    refine ⟨hw.nodes_le, hbl.le.trans (limit.le.trans hw.blinded_le), hw.free_nodup, hw.free_slot, ?_, ?_⟩
    all_goals simp [b]
  have hcov : Covers ws.val b.blinded.val.length :=
    fun i hi => hbl.symm ▸ limit.covers i ((heq i).mp hi)
  have ht' : Tracked b ws.val := fun i d c hu htag => (heq _).mpr (ht i d c hu htag)
  have hspan := limit.span
  rw [← hlw] at hspan
  conv => lhs; arg 1; equals (ok stop) => exact he
  simp only [bind_ok, hv, alloc.vec.Vec.clear, hslice]
  apply spec_bind (live_count ws hsize)
  intro count hcount
  apply spec_bind (select_sweep b hb rfl ws stop count hbl.symm hspan hsize hcov ht')
  rintro d ⟨f, hrel⟩
  rw [shrink, bind_ok, shrink, bind_ok, arena_eta, spec_ok]
  have horig : b.blinded.val = a.blinded.val.take b.blinded.val.length := by rw [hbl]; exact htake
  exact ⟨f, hrel.original rfl rfl horig (hbl.le.trans limit.le)
    (by rw [hbl]; exact limit.covers) (fun _ hs => (heq _).mpr hs)⟩


theorem Pass.back {α : Type} {R : α → α → Prop} {xs ys} (h : Pass R xs ys xs.length)
    {i : Nat} {y} (hy : ys[i]? = some y) : ∃ x, xs[i]? = some x ∧ R x y := by
  have hi := (List.getElem?_eq_some_iff.mp hy).1
  rw [h.len] at hi
  have hx := List.getElem?_eq_getElem hi
  obtain ⟨_, he, hxy⟩ := h.complete hx
  rw [hy] at he; cases he; exact ⟨_, hx, hxy⟩

theorem Rewritten.stateOf_eq {f n m} (h : Rewritten f n m) : stateOf m = stateOf n := by
  cases h with
  | other => rfl
  | branch he _ _ _ => simp [stateOf, he]

theorem Rewritten.free_eq {f n m} (h : Rewritten f n m) : isFree m = isFree n := by
  cases h <;> rfl

theorem Rewritten.branch_inv {f n D} (h : Rewritten f n (.Branch D)) :
    ∃ B, n = .Branch B ∧ D.state_mask = B.state_mask ∧
      Pass (Recode f) (childrenOf B) (childrenOf D) (childrenOf B).length := by
  cases h with
  | other he => exact absurd rfl (he _)
  | branch _ hm _ hp => exact ⟨_, rfl, hm, hp⟩

theorem Recode.lt {f x y} (h : Recode f x y) (hy : y.val < TAG) : x.val < TAG ∧ y = x := by
  unfold Recode at h
  split at h
  · omega
  · exact ⟨by omega, h⟩

theorem Recode.ge {f x y} (h : Recode f x y) (hy : TAG ≤ y.val) :
    TAG ≤ x.val ∧ y.val = f (x.val - TAG) + TAG := by
  unfold Recode at h
  split at h
  · exact ⟨by assumption, h⟩
  · subst y; contradiction

namespace Relocated
variable {a b : Arena} {ws : List U64} {f : Nat → Nat} (h : Relocated a b ws f)
include h

theorem get {i n} (hn : nodesView a i = some n) :
    ∃ m, nodesView b i = some m ∧ Rewritten f n m := by
  obtain ⟨hx, hnf⟩ := nodesView_some.mp hn
  obtain ⟨m, hm, hrel⟩ := h.nodes.complete hx
  exact ⟨m, nodesView_some.mpr ⟨hm, hrel.free_eq.trans hnf⟩, hrel⟩

theorem back {i n} (hn : nodesView b i = some n) :
    ∃ m, nodesView a i = some m ∧ Rewritten f m n := by
  obtain ⟨hx, hnf⟩ := nodesView_some.mp hn
  obtain ⟨m, hm, hrel⟩ := h.nodes.back hx
  exact ⟨m, nodesView_some.mpr ⟨hm, hrel.free_eq.symm.trans hnf⟩, hrel⟩

theorem supports (σ : Image) : Supports a σ b σ := by
  constructor
  · intro i n hn
    obtain ⟨_, hm, _⟩ := h.get hn
    exact ⟨⟨_, hm⟩, rfl⟩
  · intro i B hn
    obtain ⟨m, hm, he⟩ := h.get hn
    cases he with
    | other | branch => exact ⟨_, hm⟩

theorem real {σ} (hr : Realizes a σ) (ht : Tracked a ws) : Realizes b σ := by
  intro i m hm
  obtain ⟨n, hn, he⟩ := h.back hm
  obtain ⟨hi, hs⟩ := hr _ _ hn
  refine ⟨?_, fun r ep hst => hs _ _ (he.stateOf_eq ▸ hst)⟩
  cases he with
  | other hnb =>
    exact hi.transfer (h.supports _) (fun _ _ ⟨_, h, _⟩ => absurd h (hnb _))
  | @branch B D _ hmask _ hp =>
    obtain ⟨ts, he, hslots⟩ := hr.branch hn
    rw [he]
    refine .branch (hslots.map (by rw [maskOf, hmask]; rfl) hp.len ?_)
    intro d c t hd hc
    obtain ⟨z, hz, hrec⟩ := hp.complete hd
    refine ⟨z, hz, ?_⟩
    by_cases htag : TAG ≤ c.val
    · have hmark := ht i d c ⟨_, hn, _, rfl, hd⟩ htag
      rw [Target, ite_eq_left htag] at hc
      rw [Recode, ite_eq_left htag] at hrec
      obtain ⟨r, hget, href⟩ := hc
      rw [Target, ite_eq_left (show TAG ≤ z.val by omega), hrec, Nat.add_sub_cancel, h.table _ hmark]
      exact ⟨r, (blindedView_some.mp hget).2, href⟩
    · rw [Recode, ite_eq_right htag] at hrec
      subst z
      exact hc.transfer (h.supports _) (fun hgeq => absurd hgeq htag)

theorem original_handle {i d c} (hget : RefAt b i d c) (htag : TAG ≤ c.val) :
    ∃ z : Child, RefAt a i d z ∧ TAG ≤ z.val ∧ c.val = f (z.val - TAG) + TAG := by
  obtain ⟨_, hn, B, rfl, hd⟩ := hget
  obtain ⟨_, hm, hr⟩ := h.back hn
  obtain ⟨D, rfl, _, hp⟩ := hr.branch_inv
  obtain ⟨z, hz, hc⟩ := hp.back hd
  exact ⟨z, ⟨_, hm, D, rfl, hz⟩, hc.ge htag⟩

theorem private_refs (hp : PrivateRefs a) (ht : Tracked a ws) : PrivateRefs b := by
  intro i j d k c htag hi hj
  obtain ⟨x, hx, hx', he⟩ := h.original_handle hi htag
  obtain ⟨y, hy, hy', he'⟩ := h.original_handle hj htag
  have hv : f (x.val - TAG) = f (y.val - TAG) := Nat.add_right_cancel (he.symm.trans he')
  have heq := h.injective _ _ (ht _ _ _ hx hx') (ht _ _ _ hy hy') hv
  have hxy : x = y := UScalar.eq_of_val_eq (by omega)
  subst y; exact hp _ _ _ _ _ hx' hx hy

theorem sound {σ} (hs : Sound a σ) (ht : Tracked a ws) : Sound b σ :=
  ⟨h.wf, h.real hs.real ht, h.private_refs hs.own ht⟩

theorem child {i j} (he : ChildOf b i j) : ChildOf a i j := by
  rcases he with ⟨k, z, s, hn, rfl⟩ | ⟨B, z, hn, hm, hz, rfl⟩
  · obtain ⟨_, hm, hr⟩ := h.back hn
    cases hr; exact .inl ⟨_, _, _, hm, rfl⟩
  · obtain ⟨_, hx, hr⟩ := h.back hn
    obtain ⟨D, rfl, _, hp⟩ := hr.branch_inv
    obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
    obtain ⟨c, hc, hrec⟩ := hp.back hd
    obtain ⟨ht, rfl⟩ := hrec.lt hz
    exact .inr ⟨D, _, hx, List.mem_of_getElem? hc, ht, rfl⟩

theorem forest {σ root} (hf : Forest a root) (hr : Realizes b σ) : Forest b root := by
  refine ⟨h.wf, hr.seek, fun _ _ _ hp hq => hf.uniq _ _ _ (h.child hp) (h.child hq), ?_,
    fun _ he => hf.free _ (h.child he), ?_⟩
  · intro i B hn p q c hp hq hlt
    obtain ⟨_, hm, hh⟩ := h.back hn
    obtain ⟨D, rfl, _, hpass⟩ := hh.branch_inv
    obtain ⟨x, hx, hrx⟩ := hpass.back hp
    obtain ⟨y, hy, hry⟩ := hpass.back hq
    obtain ⟨ht, he⟩ := hrx.lt hlt
    have heq := he.symm.trans (hry.lt hlt).2
    subst y
    exact hf.nodup _ _ hm _ _ _ hx hy ht
  · intro w s hn
    obtain ⟨_, hm, he⟩ := h.back hn
    cases he; exact hf.noE _ _ hm

end Relocated


/-- Sweeping is safe to compose with the sparse root theorem: both choices of the
quarter-full test preserve completed node images and exclusive handle ownership. -/
theorem sweep_blinded_sound (a : Arena) {σ} (ha : Sound a σ) (m : Marks)
    (hlen : m.words.val.length * 64 ≤ TAG) (hc : Covers m.words.val a.blinded.val.length)
    (ht : Tracked a m.words.val) :
    arena.node_arena.NodeArena.sweep_blinded a m ⦃ b =>
      Sound b σ ∧ b.nodes.val.length = a.nodes.val.length ∧ b.free = a.free ∧
        b.blinded.val.length ≤ a.blinded.val.length ∧ (∀ i n, nodesView a i = some n →
        ∃ n', nodesView b i = some n' ∧ stateOf n' = stateOf n) ∧
        (∀ root, Forest a root → Forest b root) ⦄ := by
  apply spec_mono (sweep_blinded_spec a ha.wf m hlen hc ht)
  rintro b ⟨f, h⟩
  have hb := h.sound ha ht
  refine ⟨hb, h.nodes.len, h.free, h.size, ?_, fun _ hf => h.forest hf hb.real⟩
  intro i n hn
  obtain ⟨n', hn', he⟩ := h.get hn
  exact ⟨_, hn', he.stateOf_eq⟩

end sweep
end reth_trie_sparse.spec
