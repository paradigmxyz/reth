import RethTrieSparse.Spec.Reveal

/-! # Addresses of proof nodes and prefix order -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev Path := List (Fin 16)

/-- A node boundary in the *completed* trie. An extension consumes its key as one
step; a leaf is addressed before its own suffix. -/
inductive Route : ATrie → Path → ATrie → Prop where
  | here (t) : Route t [] t
  | ext {k t p u} (key : k ≠ []) (down : Route t p u) : Route (.ext k t) (k ++ p) u
  | slot {ts : List ATrie} {x : Fin 16} {t p u} (atX : ts[x.val]? = some t)
      (nonempty : t ≠ .empty) (down : Route t p u) : Route (.branch ts) (x :: p) u

theorem Route.canon {t p u} (h : Route t p u) (hc : Canonical t) : Canonical u := by
  induction h with
  | here => exact hc
  | ext _ _ ih => cases hc; apply ih; assumption
  | slot hx hn _ ih =>
    cases hc with
    | branch _ _ kids => exact ih (kids _ (List.mem_of_getElem? hx) hn)

theorem Route.nil {t u} (h : Route t [] u) : t = u := by
  generalize he : ([] : Path) = p at h
  cases h with
  | here => rfl
  | ext hk _ => simp [hk] at he
  | slot => contradiction

theorem Route.over_ext {k c p u} (h : Route (.ext k c) (k ++ p) u) (hne : k ≠ []) : Route c p u := by
  generalize he : k ++ p = P at h
  cases h with
  | here => simp [hne] at he
  | ext _ hd => simp at he; exact he.symm ▸ hd

theorem Route.over_branch {ts x p u} (h : Route (.branch ts) (x :: p) u) :
    ∃ t, ts[x.val]? = some t ∧ t ≠ .empty ∧ Route t p u := by
  cases h with
  | slot hx hn hd => exact ⟨_, hx, hn, hd⟩

/-- An actual route of revealed edges. Unlike the cursor, this includes the
physical branch below a compressed extension. -/
inductive Seen (a : Arena) : Idx → Path → Idx → Prop where
  | here (i) : Seen a i [] i
  | ext {i j : Idx} {k s p z} (edge : nodesView a i.val = some (.Extension k (.Revealed j) s))
      (key : k.nibbles ≠ []) (down : Seen a j p z) : Seen a i (k.nibbles ++ p) z
  | slot {i x j p z} (edge : EdgeAt a i x j) (lt : j.val < TAG)
      (down : Seen a j p z) : Seen a i (x :: p) z

theorem Seen.trans {a i j z p q} (h : Seen a i p j) (h' : Seen a j q z) : Seen a i (p ++ q) z := by
  induction h with
  | here => exact h'
  | ext he hk _ ih => rw [List.append_assoc]; exact .ext he hk (ih h')
  | slot he ht _ ih => exact .slot he ht (ih h')

theorem Opens.ext {a σ b τ} (h : Opens a σ b τ) {i k j s}
    (hn : nodesView a i = some (.Extension k (.Revealed j) s)) (hk : k.nibbles ≠ []) :
    ∃ s', nodesView b i = some (.Extension k (.Revealed j) s') := by
  obtain ⟨m, hm, hf⟩ := h.node _ _ hn
  have he := hf.idx j j rfl
  have hkey := hf.key
  rcases branchIdxOf_kind he with ⟨_, rfl⟩ | ⟨k', c, st, rfl⟩
  · simp [shortKeyOf] at hkey; exact absurd hkey hk
  · have hkk : k' = k := by
      cases k'; cases k; simp_all [shortKeyOf]
    subst k'
    cases c <;> simp [branchIdxOf] at he
    subst_vars; exact ⟨_, hm⟩

theorem Seen.opens {a σ b τ i p j} (h : Seen a i p j) (hg : Opens a σ b τ) : Seen b i p j := by
  induction h with
  | here => exact .here _
  | ext he hk _ ih =>
    obtain ⟨_, hn⟩ := hg.ext he hk
    exact .ext hn hk ih
  | slot he ht _ ih =>
    obtain ⟨B, hn, hb, hd⟩ := he
    obtain ⟨_, hm, hf⟩ := hg.node _ _ hn
    obtain ⟨B', rfl, hmask, keep⟩ := hf.keep _ rfl
    exact .slot ⟨B', hm, by rwa [hmask], by rw [hmask]; exact keep _ _ hd ht⟩ ht ih

def Visible (a : Arena) (i : Idx) (p : Path) := ∃ j, Seen a i p j

theorem Visible.opens {a σ b τ i p} (h : Visible a i p) (hg : Opens a σ b τ) : Visible b i p :=
  h.imp fun _ hs => hs.opens hg

theorem Visible.ext {a i j s p} {k : nybbles.nibbles.Nibbles} (h : Visible a i (k.nibbles ++ p)) (hk : k.nibbles ≠ [])
    (hn : nodesView a i.val = some (.Extension k (.Revealed j) s)) : Visible a j p := by
  obtain ⟨z, hz⟩ := h
  generalize he : k.nibbles ++ p = P at hz
  cases hz with
  | here => simp [hk] at he
  | ext he' _ hd =>
    rw [hn] at he'; cases he'
    simp at he
    exact ⟨z, he.symm ▸ hd⟩
  | slot he' _ _ =>
    obtain ⟨_, hb, -⟩ := he'
    rw [hn] at hb; cases hb

theorem Visible.slot {a i x j p} (h : Visible a i (x :: p)) (edge : EdgeAt a i x j) :
    j.val < TAG ∧ Visible a j p := by
  obtain ⟨_, hs⟩ := h
  obtain ⟨B, hn, -, hd⟩ := edge
  generalize he : x :: p = P at hs
  cases hs with
  | here => contradiction
  | ext he' _ _ => rw [hn] at he'; cases he'
  | slot he' ht hs =>
    cases he
    obtain ⟨_, hn', _, hd'⟩ := he'
    rw [hn] at hn'; cases hn'
    rw [hd] at hd'; cases hd'
    exact ⟨ht, _, hs⟩

theorem Visible.not_blind {a i r s} {k : nybbles.nibbles.Nibbles} (h : Visible a i k.nibbles)
    (hk : k.nibbles ≠ []) (hn : nodesView a i.val = some (.Extension k (.Blinded r) s)) : False := by
  obtain ⟨_, hs⟩ := h
  generalize he : k.nibbles = P at hs
  cases hs with
  | here => exact hk he
  | ext he' _ _ => rw [hn] at he'; cases he'
  | slot he' _ _ =>
    obtain ⟨_, hb, -⟩ := he'
    rw [hn] at hb; cases hb

/-- A valid proof may omit ancestors already in the arena. Every remaining strict
ancestor has to occur earlier in the batch. This predicate is over the inputs alone. -/
structure Addressed (a : Arena) (σ : Image) (i : Idx) (p : Path) (t : ATrie) : Prop where
  route : Route (σ i.val) p t
  ready : ∀ q r u, p = q ++ r → r ≠ [] → Route (σ i.val) q u → Visible a i q


theorem Addressed.ext {a σ j s p t} {i : Idx} {k : nybbles.nibbles.Nibbles} (h : Realizes a σ)
    (hn : nodesView a i.val = some (.Extension k (.Revealed j) s))
    (ha : Addressed a σ i (k.nibbles ++ p) t) : Addressed a σ j p t := by
  have hk := ((h.seek _ _ hn).2.2.1 _ _ _ rfl).1
  have he := h.ext hn
  obtain ⟨hroute, hready⟩ := ha
  rw [he] at hroute hready
  refine ⟨hroute.over_ext hk, ?_⟩
  intro q r u hp hr hu
  exact Visible.ext (hready _ _ _ (by rw [List.append_assoc, hp]) hr (.ext hk hu)) hk hn

theorem Addressed.slot {a σ i x j p t} (h : Realizes a σ) (he : EdgeAt a i x j)
    (hl : j.val < TAG) (ha : Addressed a σ i (x :: p) t) : Addressed a σ j p t := by
  obtain ⟨B, hn, hb, hd⟩ := he
  obtain ⟨ts, ht, hslots⟩ := h.branch hn
  obtain ⟨u, hu, htar⟩ := hslots.get hb hd
  rw [Target, ite_eq_right (Nat.not_le.mpr hl)] at htar
  obtain ⟨-, rfl, hne⟩ := htar
  obtain ⟨hroute, hready⟩ := ha
  rw [ht] at hroute hready
  obtain ⟨_, hu', _, hx⟩ := hroute.over_branch
  rw [hu] at hu'; cases hu'
  refine ⟨hx, ?_⟩
  intro q r v hp hr hv
  have hs := hready (x :: q) r v (by simp [hp]) hr (.slot hu hne hv)
  exact (hs.slot ⟨_, hn, hb, hd⟩).2

theorem Addressed.logical {a σ j n p t} {i : Idx} (h : Realizes a σ)
    (hn : nodesView a i.val = some n) (hj : branchIdxOf n i = some j)
    (ha : Addressed a σ i (shortKeyOf n ++ p) t) :
    Seen a i (shortKeyOf n) j ∧ Addressed a σ j p t := by
  rcases branchIdxOf_kind hj with ⟨B, rfl⟩ | ⟨k, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj
    subst j; exact ⟨.here _, ha⟩
  · cases ch with
    | Blinded => contradiction
    | Revealed j' =>
      simp only [branchIdxOf, Option.some.injEq] at hj
      subst j
      have hk := ((h.seek _ _ hn).2.2.1 _ _ _ rfl).1
      exact ⟨by simpa only [List.append_nil, shortKeyOf] using Seen.ext hn hk (.here j'), Addressed.ext h hn ha⟩

theorem Addressed.at_slot {a σ i x j p t} (h : Realizes a σ) (he : EdgeAt a i x j)
    (ht : TAG ≤ j.val) (ha : Addressed a σ i (x :: p) t) :
    p = [] ∧ ∃ ts, σ i.val = .branch ts ∧ ts[x.val]? = some t := by
  obtain ⟨B, hn, hb, hd⟩ := he
  obtain ⟨ts, hts, -⟩ := h.branch hn
  obtain ⟨hr, hready⟩ := ha
  rw [hts] at hr hready
  obtain ⟨u, hu, hne, hd'⟩ := hr.over_branch
  have hp : p = [] := by
    by_contra hp
    have hs := hready [x] p u rfl hp (.slot hu hne (.here _))
    exact (Nat.not_lt.mpr ht) (hs.slot ⟨_, hn, hb, hd⟩).1
  subst p
  exact ⟨rfl, _, hts, hd'.nil ▸ hu⟩

theorem Addressed.at_ext {a σ s r p t} {i : Idx} {k : nybbles.nibbles.Nibbles} (h : Realizes a σ)
    (hn : nodesView a i.val = some (.Extension k (.Blinded r) s))
    (ha : Addressed a σ i (k.nibbles ++ p) t) : p = [] ∧ σ i.val = .ext k.nibbles t := by
  obtain ⟨u, hu, -⟩ := h.blind hn
  have hk := ((h.seek _ _ hn).2.2.1 _ _ _ rfl).1
  obtain ⟨hr, hready⟩ := ha
  rw [hu] at hr hready
  have hp : p = [] := by
    by_contra hp
    exact (hready _ _ u rfl hp (by simpa using Route.ext hk (.here u))).not_blind hk hn
  subst p
  exact ⟨rfl, (hr.over_ext hk).nil ▸ hu⟩


/-- The cursor ignores intermediate physical branches. Recover a real path including
those branches and the remaining address from the head. -/
structure Focus (a : Arena) (σ : Image) (root : Idx) (base : Nat) (P : Path) (t : ATrie) (e : Entry) : Prop where
  here : Addressed a σ e.index (P.drop e.path_len.val) t
  seen : ∃ q, Seen a root q e.index ∧ P.drop base = q ++ P.drop e.path_len.val

theorem Focus.step {a σ root base P t e f} (h : Realizes a σ) (hf : Focus a σ root base P t e)
    (hl : SLink a P e f) : Focus a σ root base P t f := by
  obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, hb, hd, ht, hy⟩ := hl
  have hsplit := drop_split hpre hx
  rw [← hy] at hsplit
  obtain ⟨ha, q, hq, hp⟩ := hf
  rw [hsplit] at ha hp
  obtain ⟨hs, ha'⟩ := Addressed.logical h hn hj ha
  have he : EdgeAt a j x f.index := ⟨_, hB, hb, hd⟩
  exact ⟨Addressed.slot h he ht ha', q ++ (shortKeyOf n ++ [x]),
    hq.trans (hs.trans (.slot he ht (.here _))), by simp [hp]⟩

theorem Focus.last {a σ root base P t e} (h : Realizes a σ) :
    ∀ {r l}, Focus a σ root base P t r → SChain a P (r :: l) →
      (r :: l).getLast? = some e → Focus a σ root base P t e
  | r, [], hf, _, he => by simp at he; exact he ▸ hf
  | r, y :: l, hf, hc, he => by
    exact Focus.last (r := y) (l := l) h (hf.step h hc.1) hc.2 (by simpa using he)

theorem focus_at_head {a σ root base P t e st} (h : Realizes a σ) (hi : SInv a root base P st)
    (hl : st.getLast? = some e) (ha : Addressed a σ root (P.drop base) t) :
    Focus a σ root base P t e := by
  obtain ⟨r, l, hs, hr, hb⟩ := hi.bottom
  subst st
  apply Focus.last h _ hi.chain hl
  rw [← hr, ← hb] at ha ⊢
  exact ⟨ha, [], .here _, rfl⟩

theorem Focus.visible {a σ root base P t e b τ} (hf : Focus a σ root base P t e) (hg : Opens a σ b τ)
    {q} (hv : Visible b e.index (P.drop e.path_len.val ++ q)) : Visible b root (P.drop base ++ q) := by
  obtain ⟨u, hu, he⟩ := hf.seen
  obtain ⟨_, hz⟩ := hv
  rw [he, List.append_assoc]
  exact ⟨_, (hu.opens hg).trans hz⟩

theorem Route.leaf {k v p t} (hr : Route (.leaf k v) p t) : p = [] := by cases hr; rfl

theorem Route.extension {k v p t} (hr : Route (.ext k v) p t) :
    p = [] ∨ ∃ q, p = k ++ q := by
  cases hr with
  | here => exact .inl rfl
  | ext => exact .inr ⟨_, rfl⟩

theorem Realizes.leaf {a σ i s v k} (h : Realizes a σ) (hn : nodesView a i = some (.Leaf s v k)) :
    σ i = .leaf k.nibbles (model.toBytes v.val) := by
  have hi := (h _ _ hn).1
  generalize σ i = t at hi ⊢
  cases hi; rfl

theorem Realizes.extension {a σ i k c s} (h : Realizes a σ) (hn : nodesView a i = some (.Extension k c s)) :
    ∃ v, σ i = .ext k.nibbles v := by
  cases c with
  | Blinded => obtain ⟨_, he, -⟩ := h.blind hn; exact ⟨_, he⟩
  | Revealed => exact ⟨_, h.ext hn⟩

/-- If no hydration was needed, a node named by a valid input is already visible.
In particular an extension ending exactly at the requested path can only be skipped
when its physical branch has already been revealed. -/
theorem visible_of_skip {a σ res t} {e : Entry} {P : Path} (h : Realizes a σ) (ha : Addressed a σ e.index (P.drop e.path_len.val) t)
    (hc : Canonical (σ e.index.val)) (hout : SeekOut a P res e) (hskip : res ≠ .Blinded) :
    Visible a e.index (P.drop e.path_len.val) := by
  have hr := ha.route
  have finish : P.drop e.path_len.val = [] → Visible a e.index (P.drop e.path_len.val) :=
    fun eq => by rw [eq]; exact ⟨_, .here _⟩
  cases res with
  | Blinded => contradiction
  | RevealedSubtrie =>
    obtain ⟨s, hn⟩ := hout
    exact absurd hn (h.seek.noSub _ _)
  | EmptyRoot =>
    obtain ⟨s, hn⟩ := hout
    have hi := (h _ _ hn).1
    generalize σ e.index.val = v at hi hc
    cases hi; cases hc
  | RevealedLeaf =>
    obtain ⟨_, _, _, hn, -⟩ := hout
    rw [h.leaf hn] at hr
    exact finish hr.leaf
  | NoChild nib =>
    obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, -, hb⟩ := hout
    rw [drop_split hpre hx] at ha
    obtain ⟨_, hchild⟩ := Addressed.logical h hn hj ha
    obtain ⟨ts, he, hslots⟩ := h.branch hB
    have hh := hchild.route
    rw [he] at hh
    obtain ⟨_, hx', hne, -⟩ := hh.over_branch
    rw [hslots.absent _ x.isLt hb] at hx'
    exact absurd (Option.some.inj hx'.symm) hne
  | Diverged =>
    obtain ⟨n, hn, cases'⟩ := hout
    rcases cases' with ⟨s, v, k, rfl, -⟩ | ⟨k, c, s, rfl, hmis⟩ | ⟨hkind, hle, hback⟩
    · rw [h.leaf hn] at hr
      exact finish hr.leaf
    · obtain ⟨v, he⟩ := h.extension hn
      rw [he] at hr
      rcases hr.extension with he | ⟨_, he⟩
      · exact finish he
      · simp [he] at hmis
    · cases n <;> try contradiction
      case Branch =>
        simp only [shortKeyOf, List.length_nil, Nat.add_zero] at hle
        exact finish (List.drop_eq_nil_of_le hle)
      case Extension k c s =>
        obtain ⟨v, he⟩ := h.extension hn
        rw [he] at hr
        rcases hr.extension with he | ⟨q, he⟩
        · exact finish he
        have hlen := congrArg List.length he
        simp only [List.length_append, List.length_drop] at hlen
        simp only [shortKeyOf] at hle hback
        have hk := ((h.seek _ _ hn).2.2.1 _ _ _ rfl).1
        have := List.length_pos_iff.mpr hk
        have hlen' : P.length = e.path_len.val + k.nibbles.length := by omega
        have hq : q = [] := List.length_eq_zero_iff.mp (by omega)
        subst q; rw [he]
        cases c with
        | Blinded => exact absurd rfl (hback hlen')
        | Revealed => exact ⟨_, .ext hn hk (.here _)⟩

end reth_trie_sparse.spec
