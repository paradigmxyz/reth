import RethTrieSparse.Spec.ProofPath

/-! # An ordered proof slice, independent of the cursor execution -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

theorem Route.trans {t p u q v} (h : Route t p u) (hd : Route u q v) : Route t (p ++ q) v := by
  induction h with
  | here => exact hd
  | ext hk _ ih => rw [List.append_assoc]; exact .ext hk (ih hd)
  | slot hx hn _ ih => exact .slot hx hn (ih hd)

theorem Route.unique {t p u v} (h : Route t p u) (h' : Route t p v) : u = v := by
  induction h with
  | here => exact h'.nil
  | ext hk _ ih => exact ih (h'.over_ext hk)
  | slot hx _ _ ih =>
    obtain ⟨_, he, _, hh⟩ := h'.over_branch
    rw [hx] at he; cases he; exact ih hh

theorem Route.height {t p u} (h : Route t p u) : p.length + spec.height u ≤ spec.height t := by
  induction h with
  | here => simp
  | ext _ _ ih => rw [List.length_append, spec.height]; omega
  | slot hx _ _ ih =>
    have := height_le_heightList (List.mem_of_getElem? hx)
    rw [List.length_cons, spec.height]; omega

theorem Seen.route {a σ i p j} (h : Seen a i p j) (hs : Realizes a σ) :
    Route (σ i.val) p (σ j.val) := by
  induction h with
  | here => exact .here _
  | ext he hk _ ih => rw [hs.ext he]; exact .ext hk ih
  | slot he ht _ ih =>
    obtain ⟨_, hn, hb, hd⟩ := he
    obtain ⟨ts, heq, hslots⟩ := hs.branch hn
    obtain ⟨_, hx, htar⟩ := hslots.get hb hd
    rw [Target, ite_eq_right (Nat.not_le.mpr ht)] at htar
    obtain ⟨-, rfl, hne⟩ := htar
    rw [heq]; exact .slot hx hne ih

abbrev relative (base : Path) (p : ProofNode) : Path := p.path.nibbles.drop base.length

structure ValidProof (base : Path) (t : ATrie) (p : ProofNode) : Prop where
  prefixEq : p.path.nibbles.take base.length = base
  proof : ∃ u, Route t (relative base p) u ∧ Describes p.node u

theorem ValidProof.depth {base t p} (h : ValidProof base t p) : base.length ≤ p.path.nibbles.length := by
  have := congrArg List.length h.prefixEq
  rw [List.length_take] at this; omega

theorem ValidProof.bound {base t p} (h : ValidProof base t p) (hh : base.length + height t ≤ 64)
    {e} (he : p.node = .Extension e) : p.path.nibbles.length + e.key.nibbles.length ≤ 64 := by
  obtain ⟨u, hr, hd⟩ := h.proof
  have hv := hr.height
  rw [he] at hd
  cases hd
  rw [relative, List.length_drop, height] at hv
  omega

/-- All nodes are locally valid for the *same* completion. A strict ancestor must
already be visible or be named earlier. Siblings need not be sorted. -/
structure Proofs (a : Arena) (root : Idx) (base : Path) (t : ATrie) (ps : List ProofNode) : Prop where
  valid : ∀ p ∈ ps, ValidProof base t p
  order : ∀ pre p rest, ps = pre ++ p :: rest → ∀ q r u, relative base p = q ++ r → r ≠ [] →
    Route t q u → Visible a root q ∨ ∃ v ∈ pre, relative base v = q

theorem Proofs.advance {a σ b τ root base t ps qs} (h : Proofs a root base t (ps ++ qs))
    (hg : Opens a σ b τ) (seen : ∀ p ∈ ps, Visible b root (relative base p)) : Proofs b root base t qs := by
  refine ⟨fun p hp => h.valid _ (List.mem_append_right _ hp), ?_⟩
  intro pre p rest he q r u hp hr hu
  rcases h.order (ps ++ pre) p rest (by rw [List.append_assoc, he]) q r u hp hr hu with hv | ⟨v, hv, hvq⟩
  · exact .inl (hv.opens hg)
  · rcases List.mem_append.mp hv with hv | hv
    · exact .inl (hvq ▸ seen _ hv)
    · exact .inr ⟨v, hv, hvq⟩

theorem Proofs.head {a base p ps} {σ : Image} {root : Idx} (h : Proofs a root base (σ root.val) (p :: ps)) :
    ∃ t, Addressed a σ root (relative base p) t ∧ Describes p.node t := by
  obtain ⟨t, hr, hd⟩ := (h.valid _ (.head _)).proof
  refine ⟨t, ⟨hr, ?_⟩, hd⟩
  intro q r u he hn hu
  simpa using h.order [] p ps rfl q r u he hn hu

/-- What the adjacent-branch optimization is allowed to consume. -/
def Adjacent (p q : ProofNode) : Prop :=
  ∃ e B, p.node = .Extension e ∧ q.node = .Branch B ∧
    q.path.nibbles = p.path.nibbles ++ e.key.nibbles

theorem Adjacent.relative {p q} (h : Adjacent p q) {base t} (hp : ValidProof base t p)
    {e} (he : p.node = .Extension e) : spec.relative base q = spec.relative base p ++ e.key.nibbles := by
  obtain ⟨_, _, he', _, hq⟩ := h
  rw [he] at he'; cases he'
  rw [spec.relative, hq, List.drop_append_of_le_length hp.depth]

theorem Adjacent.pair {p q} (h : Adjacent p q) {base t u} (hp : ValidProof base t p)
    (hq : ValidProof base t q) (hr : Route t (spec.relative base p) u) (hd : Describes p.node u) :
    Paired p (some q) u := by
  refine ⟨hd, ?_⟩
  rintro _ heq
  cases heq
  obtain ⟨e, B, he, hb, hpq⟩ := h
  have hre : spec.relative base q = spec.relative base p ++ e.key.nibbles :=
    Adjacent.relative ⟨_, _, he, hb, hpq⟩ hp he
  rw [he] at hd
  cases hd with
  | @ext e child hk _ =>
    obtain ⟨v, hv, hd'⟩ := hq.proof
    rw [hb] at hd'
    cases hd' with
    | branch hB =>
      have hr' : Route t (spec.relative base q) child := by
        rw [hre]
        exact hr.trans (by simpa using Route.ext hk (.here child))
      rw [hr'.unique hv]
      exact ⟨e, B, _, he, hb, rfl, hB⟩


/-- The call's optional index is safe to read. Each consumed node has become visible,
including a branch supplied together with its extension. -/
def Hit (a : Arena) (σ : Image) (e : Entry) (P : Path) (q : Option ProofNode)
    (t : ATrie) (y : Option Idx × Arena × ProofNode) : Prop :=
  (∀ i, y.1 = some i → ∃ n, nodesView y.2.1 i.val = some n) ∧
  ∃ τ j, Opened a σ y.2.1 τ ∧ Seen y.2.1 e.index (P.drop e.path_len.val) j ∧ τ j.val = t ∧
    (∀ u, q = some u → ∃ k z s, nodesView y.2.1 j.val = some (.Extension k (.Revealed z) s))

theorem reveal_hit {a σ} (h : Sound a σ) (ac : Cursor) (p : ProofNode) (q : Option ProofNode)
    {e : Entry} {t} (hpath : ac.path = p.path) (hl : ac.stack.val.getLast? = some e)
    (hout : SeekOut a p.path.nibbles .Blinded e) (ha : Addressed a σ e.index
      (p.path.nibbles.drop e.path_len.val) t) (hc : Canonical (σ e.index.val))
    (hp : Paired p q t) (cap : a.nodes.val.length + 2 ≤ TAG) (room : a.blinded.val.length + 16 ≤ TAG) :
    arena.ArenaParallelSparseTrie.reveal_node a ac p q .Blinded ⦃ y => Hit a σ e p.path.nibbles q t y ⦄ := by
  obtain ⟨n, hn, hpre, hle, kind⟩ := hout
  rcases kind with ⟨k, r, s, rfl⟩ | ⟨j, B, x, c, hj, hB, hx, hb, hd, ht⟩
  · simp only [shortKeyOf] at hle hpre
    have hsplit : p.path.nibbles.drop e.path_len.val =
        k.nibbles ++ p.path.nibbles.drop (e.path_len.val + k.nibbles.length) := by
      conv => lhs; rw [← List.take_append_drop k.nibbles.length (p.path.nibbles.drop e.path_len.val)]
      rw [hpre, List.drop_drop]
    rw [hsplit] at ha
    obtain ⟨hempty, him⟩ := Addressed.at_ext h.real hn ha
    have hdepth : p.path.nibbles.length = e.path_len.val + k.nibbles.length := by
      have := congrArg List.length hempty; rw [List.length_drop, List.length_nil] at this; omega
    rw [him] at hc
    obtain ⟨ts, rfl⟩ : ∃ ts, t = .branch ts := by
      cases hc with
      | ext _ hbr _ => cases t <;> simp_all only [ATrie.isBranch, Bool.false_eq_true]; exact ⟨_, rfl⟩
    obtain ⟨hd, hq⟩ := hp
    generalize hpn : p.node = z at hd
    cases hd with
    | branch hpr =>
      apply spec_mono (reveal_extension a h ac p q hpath hl hn hpre hdepth him hpn hpr cap room)
      rintro y ⟨τ, j, hop, hy, hnew, hτ⟩
      refine ⟨fun _ he => by rw [hy] at he; contradiction, τ, j, hop, ?_, hτ, ?_⟩
      · rw [hsplit, hempty]
        exact .ext hnew ((h.real.seek _ _ hn).2.2.1 _ _ _ rfl).1 (.here _)
      · intro u hu
        obtain ⟨_, _, _, he, -⟩ := hq u hu
        rw [hpn] at he; cases he
  · have hsplit := drop_split hpre hx
    rw [hsplit] at ha
    obtain ⟨hs, ha'⟩ := Addressed.logical h.real hn hj ha
    obtain ⟨hempty, ts, he, ht'⟩ := Addressed.at_slot h.real ⟨_, hB, hb, hd⟩ ht ha'
    apply spec_mono (reveal_branch a h ac p q hpath hl hn hj hB he hpre hx hb hd ht ht' hp cap room)
    rintro y ⟨τ, z, m, hop, hy, edge, hz, hm, hτ, hpartner⟩
    refine ⟨fun i he => by rw [hy] at he; cases he; exact ⟨_, hm⟩, τ, z, hop, ?_, hτ, ?_⟩
    · rw [hsplit, hempty]
      exact (hs.opens hop.grows).trans (.slot edge hz (.here _))
    · intro u hu
      obtain ⟨_, _, _, rfl⟩ := hpartner u hu
      exact ⟨_, _, _, hm⟩

theorem open_visible {a σ base ps e} {root : Idx} {p : ProofNode} {ac : Cursor} {q : Option ProofNode} (h : Sound a σ) (hc : Canonical (σ root.val))
    (proofs : Proofs a root base (σ root.val) (p :: ps))
    (hpath : ac.path = p.path) (hi : SInv a root base.length p.path.nibbles ac.stack.val)
    (hl : ac.stack.val.getLast? = some e) (hout : SeekOut a p.path.nibbles .Blinded e)
    (hpair : ∀ u, q = some u → u ∈ ps ∧ Adjacent p u)
    (cap : a.nodes.val.length + 2 ≤ TAG) (room : a.blinded.val.length + 16 ≤ TAG) :
    arena.ArenaParallelSparseTrie.reveal_node a ac p q .Blinded ⦃ y =>
      (∀ i, y.1 = some i → ∃ n, nodesView y.2.1 i.val = some n) ∧
      (∃ τ, Opened a σ y.2.1 τ) ∧ ∀ v ∈ p :: q.toList, Visible y.2.1 root (relative base v) ⦄ := by
  obtain ⟨t, ha, hd⟩ := proofs.head
  have hp := proofs.valid p (.head _)
  have focus := focus_at_head h.real hi hl ha
  obtain ⟨pre, hs, he⟩ := focus.seen
  have hcan := (hs.route h.real).canon hc
  have hq : Paired p q t := by
    cases q with
    | none => exact ⟨hd, by simp⟩
    | some u =>
      obtain ⟨hmem, hadj⟩ := hpair u rfl
      exact hadj.pair hp (proofs.valid _ (.tail _ hmem)) ha.route hd
  apply spec_mono (reveal_hit h ac p q hpath hl hout focus.here hcan hq cap room)
  rintro y ⟨hget, τ, j, hop, hseen, ht, hpartner⟩
  have hvis : Seen y.2.1 root (relative base p) j := by rw [relative, he]; exact (hs.opens hop.grows).trans hseen
  refine ⟨hget, ⟨τ, hop⟩, ?_⟩
  intro v hv
  rcases List.mem_cons.mp hv with rfl | hm
  · exact ⟨_, hvis⟩
  · have hvq : q = some v := by cases q <;> simp_all only [Option.toList_none, Option.toList_some,
      List.not_mem_nil, List.mem_singleton, Option.some.injEq, eq_comm]
    obtain ⟨_, hadj⟩ := hpair v hvq
    obtain ⟨k, z, s, hn⟩ := hpartner v hvq
    obtain ⟨ext, B, hex, hb, hpath'⟩ := hadj
    rw [hex] at hd
    cases hd with
    | ext _ _ =>
      have him := hop.sound.real.ext hn
      rw [ht] at him
      have hk := (ATrie.ext.inj him).1
      rw [Adjacent.relative ⟨ext, B, hex, hb, hpath'⟩ hp hex, hk]
      have hk' := ((hop.sound.real.seek _ _ hn).2.2.1 _ _ _ rfl).1
      exact ⟨z, hvis.trans (by simpa using Seen.ext hn hk' (.here z))⟩


/-- The input condition does not mention what seek returns. If a proof targets
a strict descendant of a blinded branch, prefix order would require that very
branch to be both visible and hidden. -/
theorem reveal_node_spec {a σ base ps e} {root : Idx} {p : ProofNode} {ac : Cursor}
    {q : Option ProofNode} {res} (h : Sound a σ) (hc : Canonical (σ root.val))
    (proofs : Proofs a root base (σ root.val) (p :: ps))
    (hpath : ac.path = p.path) (hi : SInv a root base.length p.path.nibbles ac.stack.val)
    (hl : ac.stack.val.getLast? = some e) (hout : SeekOut a p.path.nibbles res e)
    (hpair : ∀ u, q = some u → res = .Blinded ∧ u ∈ ps ∧ Adjacent p u)
    (cap : a.nodes.val.length + 2 ≤ TAG) (room : a.blinded.val.length + 16 ≤ TAG) :
    arena.ArenaParallelSparseTrie.reveal_node a ac p q res ⦃ y =>
      (∀ i, y.1 = some i → ∃ n, nodesView y.2.1 i.val = some n) ∧
      (∃ τ, Opened a σ y.2.1 τ) ∧ ∀ v ∈ p :: q.toList, Visible y.2.1 root (relative base v) ⦄ := by
  by_cases hres : res = .Blinded
  · subst res
    exact open_visible h hc proofs hpath hi hl hout (fun u hu => (hpair u hu).2) cap room
  have hq : q = none := by
    cases q with
    | none => rfl
    | some q => exact absurd (hpair _ rfl).1 hres
  subst q
  obtain ⟨t, ha, -⟩ := proofs.head
  have focus := focus_at_head h.real hi hl ha
  obtain ⟨pre, hs, he⟩ := focus.seen
  have hcan := (hs.route h.real).canon hc
  have skip : arena.ArenaParallelSparseTrie.reveal_node a ac p none res = ok (none, a, p) := by
    cases res <;> first | contradiction | simp [arena.ArenaParallelSparseTrie.reveal_node]
  rw [skip, spec_ok]
  refine ⟨by simp, ⟨σ, .refl h⟩, ?_⟩
  intro v hv
  simp at hv; subst v
  obtain ⟨j, hj⟩ := visible_of_skip h.real focus.here hcan hout hres
  rw [relative, he]
  exact ⟨j, hs.trans hj⟩

end reth_trie_sparse.spec
