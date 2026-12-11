import RethTrieSparse.Spec.WalkInv

/-! # The hashing walk, part 3: `ArenaCursor::next` -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

/-- What `next` hands back (as the descend loop returns it): the walk is done, or the head is
ready to be encoded — an extension with a blinded branch, or a branch- or extension node all of
whose children are done. -/
def NextPost (a : Arena) (root : arena.node_arena.Index) (base : Nat) (Q : Prop)
    (r : arena.cursor.NextResult × alloc.vec.Vec Entry × nybbles.nibbles.Nibbles × Bool) : Prop :=
  let c' : Cursor := { stack := r.2.1, path := r.2.2.1, needs_pop := r.2.2.2 }
  match r.1 with
  | .Done => c'.stack.val = [] ∧ Q
  | .NonBranch => c'.needs_pop = true ∧ Core a root base c' ∧ ∃ e nod, c'.stack.val.getLast? = some e ∧
      nodesView a e.index.val = some nod ∧ descendable nod = true ∧ branchIdxOf nod e.index = none
  | .Branch => c'.needs_pop = true ∧ Core a root base c' ∧ ∃ e nod j B, c'.stack.val.getLast? = some e ∧
      nodesView a e.index.val = some nod ∧ descendable nod = true ∧ branchIdxOf nod e.index = some j ∧
      nodesView a j.val = some (.Branch B) ∧ ∀ d, ¬ DescendAt a B d

theorem last_mut_concat {T : Type} (s : Slice T) (es : List T) (e : T) (h : s.val = es ++ [e]) :
    ∃ back, core.slice.Slice.last_mut s = ok (some e, back) ∧ ∀ y, (back (some y)).val = es ++ [y] := by
  have hl : s.val.getLast? = some e := by simp [h]
  unfold core.slice.Slice.last_mut; rw [hl]
  exact ⟨_, rfl, fun y => by simp [h]⟩

theorem last_mut_nil {T : Type} (s : Slice T) (h : s.val = []) :
    ∃ back, core.slice.Slice.last_mut s = ok (none, back) ∧ back none = s := by
  have hl : s.val.getLast? = none := by simp [h]
  unfold core.slice.Slice.last_mut; rw [hl]
  exact ⟨_, rfl, rfl⟩

theorem extension_key_spec (nod : Node) :
    arena.nodes.ArenaSparseNode.extension_key nod =
      ok (match nod with | .Extension k _ _ => some k | _ => none) := by
  cases nod <;> rfl

theorem short_key_spec (nod : Node) :
    ∃ sk : nybbles.nibbles.Nibbles, sk.nibbles = shortKeyOf nod ∧ ∀ {X : Type} (k : nybbles.nibbles.Nibbles → Result X),
      (do
        let o2 ← arena.nodes.ArenaSparseNode.extension_key nod
        let o3 ← core.option.OptionShared0T.copied nybbles.nibbles.Nibbles.Insts.CoreMarkerCopy o2
        let short_key ← core.option.Option.unwrap_or_default nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault o3
        k short_key) = k sk := by
  cases nod with
  | Extension key ch st =>
    exact ⟨key, rfl, fun k => by simp [extension_key_spec, core.option.OptionShared0T.copied,
      core.option.Option.unwrap_or_default]⟩
  | _ =>
    exact ⟨⟨[], by simp⟩, rfl, fun k => by simp [extension_key_spec, core.option.OptionShared0T.copied,
      core.option.Option.unwrap_or_default, nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault,
      nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault.default]⟩

theorem Core.congr {a : Arena} {root : arena.node_arena.Index} {base : Nat} {c c' : Cursor}
    (h : Core a root base c) (hs : c'.stack.val = c.stack.val) (hp : c'.path = c.path) : Core a root base c' :=
  ⟨by rw [hs]; exact h.entered, by rw [hs, hp]; exact h.path, by rw [hs]; exact h.chain,
    by rw [hs]; exact h.bottom⟩

theorem subtreeAt_occ {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : ∃ n, nodesView a i.val = some n := by
  cases f with
  | zero => simp [subtreeAt] at h
  | succ f =>
    unfold subtreeAt at h
    cases hn : nodesView a i.val with
    | none => rw [hn] at h; simp at h
    | some n => exact ⟨n, rfl⟩

theorem subtreeAt_pos {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : ∃ f', f = f' + 1 := by
  cases f with
  | zero => simp [subtreeAt] at h
  | succ f => exact ⟨f, rfl⟩

theorem chain_snoc {a : Arena} : ∀ {l : List Entry} {x y : Entry}, Chain a (l ++ [x]) → Link a x y →
    Chain a (l ++ [x, y])
  | [], _, _, _, hl => ⟨hl, trivial⟩
  | [z], _, _, hc, hl => ⟨hc.1, hl, trivial⟩
  | z :: w :: rest, x, y, hc, hl => ⟨hc.1, chain_snoc (l := w :: rest) hc.2 hl⟩

theorem descendable_kind {n : Node} (h : descendable n = true) : (n matches .Branch _ | .Extension ..) := by
  cases n <;> first | rfl | (exfalso; revert h; simp [descendable])

/-- The measure of the descend loop: the room left below the head's path. -/
def descendMeasure (c : Cursor) : Nat :=
  match c.stack.val.getLast? with
  | some e => 65 - e.path_len.val
  | none => 0

theorem descend_spec (a : Arena) (root : arena.node_arena.Index) (base : Nat) (Q : Prop) (c : Cursor)
    (hc : Core a root base c) (hnp : c.needs_pop = false)
    (hh : ∀ e, c.stack.val.getLast? = some e → Scanning a e) (hq : c.stack.val = [] → Q) :
    arena.cursor.ArenaCursor.next_loop0 scanInst c a () ⦃ NextPost a root base Q ⦄ := by
  unfold arena.cursor.ArenaCursor.next_loop0
  apply loop.spec_decr_nat descendMeasure
    (fun c => Core a root base c ∧ c.needs_pop = false ∧ (∀ e, c.stack.val.getLast? = some e → Scanning a e) ∧
      (c.stack.val = [] → Q))
  · rintro c ⟨hc, hnp, hh, hq⟩
    unfold arena.cursor.ArenaCursor.next_loop0.body
    simp only [lift, alloc.vec.Vec.deref_mut, bind_ok, uncurry_apply_pair]
    rcases List.eq_nil_or_concat c.stack.val with hnil | ⟨es, e, hes⟩
    · obtain ⟨back, hlm, hb⟩ := last_mut_nil c.stack.slice hnil
      simp only [hlm, bind_ok, uncurry_apply_pair, hb, spec_ok]
      exact ⟨hnil, hq hnil⟩
    · have hes2 : c.stack.val = es ++ [e] := by rw [hes]; simp
      have hes' : c.stack.slice.val = es ++ [e] := hes2
      obtain ⟨back, hlm, hb⟩ := last_mut_concat _ es e hes'
      have hlast : c.stack.val.getLast? = some e := by rw [hes2]; simp
      obtain ⟨nod, hnd, hdesc, hdone⟩ := hh e hlast
      obtain ⟨f, t, nod', ht, hnd', -, hbound⟩ := hc.entered e (by rw [hes2]; simp)
      rw [hnd] at hnd'; cases hnd'
      have hv : ({ slice := back (some e) } : alloc.vec.Vec Entry).val = c.stack.val := by
        show (back (some e)).val = _; rw [hb, hes2]
      have hcore' : Core a root base { stack := { slice := back (some e) }, path := c.path, needs_pop := true } :=
        hc.congr hv rfl
      simp only [hlm, bind_ok, uncurry_apply_pair, branch_idx_spec a e.index nod hnd]
      cases hj : branchIdxOf nod e.index with
      | none =>
        simp only [spec_ok]
        exact ⟨rfl, hcore', e, nod, by rw [hv, hlast], hnd, hdesc, hj⟩
      | some j =>
        obtain ⟨B, ts, hB, hts, hheight⟩ := denotes_branchlike ht hnd hj
        obtain ⟨sk, hskn, hsk'⟩ := short_key_spec nod
        obtain ⟨it, hnew, hit⟩ := iter_new_spec B.state_mask
        simp only [index_spec a j _ hB, branch_ref_branch, index_spec a e.index nod hnd, bind_ok]
        rw [hsk', hnew, bind_ok]
        have hlen := children_len hts
        have hocc : ChildrenOcc a B := by
          intro d c' hd hc' hcb
          obtain ⟨tc, htc, -⟩ := denotes_child hts hd hc' hcb
          exact subtreeAt_occ htc
        have hpl : (UScalar.cast UScalarTy.Usize e.path_len : Std.Usize).val = e.path_len.val := by
          rw [UScalar.cast_val_eq]; apply Nat.mod_eq_of_lt; have := e.path_len.hBounds
          rcases System.Platform.numBits_eq with h | h <;> simp [UScalarTy.numBits, h] at this ⊢ <;> omega
        have hstart : (UScalar.cast UScalarTy.Usize e.next_dense_idx : Std.Usize).val = e.next_dense_idx.val := by
          rw [UScalar.cast_val_eq]; apply Nat.mod_eq_of_lt; have := e.next_dense_idx.hBounds
          rcases System.Platform.numBits_eq with h | h <;> simp [UScalarTy.numBits, h] at this ⊢ <;> omega
        have hesl : es.length + 2 < U32.max := by
          have := chain_length (hes2 ▸ hc.chain); have := e.path_len.hBounds
          simp [U32.max, U32.numBits, UScalarTy.numBits] at *; omega
        have hPe : e.path_len.val ≤ c.path.nibbles.length := hc.path e (by rw [hes2]; simp)
        apply spec_bind (scan_spec a B j { slice := back (some e) } es e c.path c.needs_pop _ sk _ _ it 0 hB hocc hlen
          (by rw [hv, hes2]) hesl (by rw [hpl]; exact hPe) (by rw [hpl, hskn]; omega) hit (fun d _ h => absurd h (by omega)))
        rintro ⟨self1, desc⟩ hpost
        rw [hpl, hstart] at hpost
        change WP.spec (if desc = true then ok (ControlFlow.cont self1)
          else ok (ControlFlow.done (arena.cursor.NextResult.Branch, self1.stack, self1.path, true))) _
        rcases hpost with ⟨hd, rfl, hnone⟩ | ⟨hd, d, child, h', ce, hds, hdl, hch, hcb, hdesc', hmin, hstk, hhi, hhp, hhn,
            hci, hcp, hcn, hpath, hnp'⟩
        · -- Nothing left to descend into: the head is ready.
          subst hd
          rw [if_neg (by decide), spec_ok]
          refine ⟨rfl, hcore', e, nod, j, B, by rw [hv, hlast], hnd, hdesc, hj, hB, fun d' hd' => ?_⟩
          rcases Nat.lt_or_ge d' e.next_dense_idx.val with h | h
          · exact hdone j B hj hB d' h hd'
          · exact hnone d' h hd'.1 hd'
        · -- Descend into the child at dense position d.
          subst hd
          rw [if_pos rfl, spec_ok]
          obtain ⟨-, c'', nc, hc'', hcb', hnc, hdnc⟩ := hdesc'
          rw [hch] at hc''; cases hc''
          obtain ⟨tc, htc, hhc⟩ := denotes_child hts hdl hch hcb
          obtain ⟨fc, rfl⟩ := subtreeAt_pos htc
          have hpl' : ce.path_len.val = e.path_len.val + (shortKeyOf nod).length + 1 := by rw [hcp, hskn]
          have hnewlen : self1.path.nibbles.length = e.path_len.val + (shortKeyOf nod).length + 1 := by
            rw [hpath]; simp only [List.length_append, List.length_take, List.length_singleton, hskn]; omega
          refine ⟨⟨⟨?entered, ?path, ?chain, ?bottom⟩, by rw [hnp', hnp], ?scan, by rw [hstk]; simp⟩, ?meas⟩
          case entered =>
            intro x hx
            rw [hstk] at hx
            rcases List.mem_append.mp hx with hx | hx
            · exact hc.entered x (by rw [hes2]; simp [hx])
            · simp at hx
              rcases hx with rfl | rfl
              · exact ⟨fc + 1, t, nod, by rw [hhi]; exact ht, by rw [hhi]; exact hnd, by cases nod <;> simp_all [descendable],
                  by rw [hhp]; exact hbound⟩
              · exact ⟨fc, tc, nc, by rw [hci]; exact htc, by rw [hci]; exact hnc, by cases nc <;> simp_all [descendable], by
                  rw [hpl']; omega⟩
          case path =>
            intro x hx
            rw [hstk] at hx
            rw [hnewlen]
            rcases List.mem_append.mp hx with hx | hx
            · have := chain_path_lt (hes2 ▸ hc.chain) x hx; omega
            · simp at hx; rcases hx with rfl | rfl
              · rw [hhp]; omega
              · omega
          case chain =>
            rw [hstk]
            apply chain_snoc (chain_append_last (hes2 ▸ hc.chain) hhi hhp)
            refine ⟨nod, j, B, by rw [hhi]; exact hnd, hdesc, by rw [hhi]; exact hj, hB, by omega, ?_, ?_, ?_, ?_⟩
            · rw [hhn, Nat.add_sub_cancel, hci]; exact hch
            · rw [hci]; exact hcb
            · rw [hhn, Nat.add_sub_cancel]
              intro d' hd'
              rcases Nat.lt_or_ge d' e.next_dense_idx.val with h | h
              · exact hdone j B hj hB d' h
              · exact hmin d' h hd'
            · rw [hpl', hhp]
          case bottom =>
            intro x hx
            rw [hstk] at hx
            cases es with
            | nil =>
              simp at hx; subst hx; rw [hhi, hhp]
              exact hc.bottom e (by rw [hes2]; simp)
            | cons y ys =>
              simp at hx; subst hx
              exact hc.bottom y (by rw [hes2]; simp)
          case scan =>
            intro x hx
            rw [hstk] at hx; simp at hx; subst hx
            refine ⟨nc, by rw [hci]; exact hnc, hdnc, fun _ _ _ _ d' hd' => ?_⟩
            rw [hcn] at hd'; omega
          case meas =>
            unfold descendMeasure
            rw [hstk, hlast]; simp only [List.getLast?_append, List.getLast?_cons_cons, List.getLast?_singleton,
              Option.some_or]
            omega
  · exact ⟨hc, hnp, hh, hq⟩


theorem Core.pop {a : Arena} {root : arena.node_arena.Index} {base : Nat} {c c' : Cursor} {es : List Entry} {e : Entry}
    (h : Core a root base c) (hs : c.stack.val = es ++ [e]) (hs' : c'.stack.val = es) (hp : c'.path = c.path) :
    Core a root base c' := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro x hx; exact h.entered x (by rw [hs]; rw [hs'] at hx; simp [hx])
  · intro x hx; rw [hp]; exact h.path x (by rw [hs]; rw [hs'] at hx; simp [hx])
  · rw [hs']; exact chain_prefix (l₂ := [e]) (hs ▸ h.chain)
  · intro x hx; rw [hs'] at hx
    cases es with
    | nil => simp at hx
    | cons y ys => simp at hx; subst hx; exact h.bottom y (by rw [hs]; simp)

/-- After its child at `next - 1` is cached, the parent is scanning again. -/
theorem scanning_of_link {a : Arena} {p e : Entry} (hl : Link a p e) (hc : IsCached a e.index) : Scanning a p := by
  obtain ⟨nod, j, B, hnd, hdesc, hj, hB, h1, hch, hcb, hdone, -⟩ := hl
  refine ⟨nod, hnd, hdesc, fun j' B' hj' hB' d hd => ?_⟩
  rw [hj] at hj'; cases hj'; rw [hB] at hB'; cases hB'
  rcases Nat.lt_or_ge d (p.next_dense_idx.val - 1) with h | h
  · exact hdone d h
  · have : d = p.next_dense_idx.val - 1 := by omega
    subst this
    rintro ⟨-, c, n, hc', -, hn, hdn⟩
    rw [hch] at hc'; cases hc'
    obtain ⟨n', r, ep, hn', hst⟩ := hc
    rw [hn] at hn'; cases hn'
    cases n <;> simp_all [descendable, stateOf]

theorem chain_last_link {a : Arena} : ∀ {es : List Entry} {p e : Entry}, Chain a (es ++ [p, e]) → Link a p e
  | [], _, _, h => h.1
  | [_], _, _, h => h.2.1
  | _ :: y :: rest, _, _, h => chain_last_link (es := y :: rest) h.2

/-- `ArenaCursor::next` leaves the arena alone and returns what `NextPost` describes; when the walk is
done, the root is cached. -/
theorem next_spec (a : Arena) (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (hinv : Inv a root base c) (hne : c.stack.val ≠ []) :
    arena.cursor.ArenaCursor.next scanInst c a () ⦃ fun r => r.2.2 = a ∧
      NextPost a root base (IsCached a root) (r.1, r.2.1.stack, r.2.1.path, r.2.1.needs_pop) ⦄ := by
  obtain ⟨hc, hh⟩ := hinv
  unfold arena.cursor.ArenaCursor.next
  obtain ⟨es, e, hes⟩ : ∃ es e, c.stack.val = es ++ [e] := by
    rcases List.eq_nil_or_concat c.stack.val with h | ⟨es, e, h⟩
    · exact absurd h hne
    · exact ⟨es, e, by simpa using h⟩
  have hlast : c.stack.val.getLast? = some e := by rw [hes]; simp
  cases hpop : c.needs_pop with
  | false =>
    have hs := hh e hlast
    rw [hpop] at hs
    simp only [hpop, Bool.false_eq_true, ite_false, bind_ok, uncurry_apply_pair]
    apply spec_bind (descend_spec a root base (IsCached a root) c hc hpop
      (fun e' he' => by rw [hlast] at he'; cases he'; simpa using hs) (fun h => absurd h hne))
    rintro ⟨nr, v, n, b⟩ hpost
    simp only [uncurry_apply_pair, spec_ok]
    exact ⟨by first | rfl | trivial, hpost⟩
  | true =>
    have hcached := hh e hlast
    rw [hpop] at hcached
    simp only [ite_true] at hcached
    obtain ⟨nod, r, ep, hnd, hst⟩ := hcached
    obtain ⟨c2, hp, hs2, hpath2, hnp2⟩ := cursor_pop_clean c a es e nod hes hnd hst
    simp only [hpop, ite_true, hp, bind_ok, uncurry_apply_pair]
    have hc2 := hc.pop hes hs2 hpath2
    apply spec_bind (descend_spec a root base (IsCached a root) c2 hc2 hnp2 ?scan ?empty)
    · rintro ⟨nr, v, n, b⟩ hpost
      simp only [uncurry_apply_pair, spec_ok]
      exact ⟨by first | rfl | trivial, hpost⟩
    case scan =>
      intro p hp'
      rw [hs2] at hp'
      obtain ⟨es', hes'⟩ : ∃ es', es = es' ++ [p] := by
        rcases List.eq_nil_or_concat es with h | ⟨es', p', h⟩
        · subst h; simp at hp'
        · rw [h] at hp' ⊢; simp at hp'; subst hp'; exact ⟨es', by simp⟩
      have hl : Link a p e := by
        have := hc.chain; rw [hes, hes'] at this
        exact chain_last_link (es := es') (by simpa using this)
      exact scanning_of_link hl ⟨nod, r, ep, hnd, hst⟩
    case empty =>
      intro hnil
      rw [hs2] at hnil; subst hnil
      obtain ⟨hroot, -⟩ := hc.bottom e (by rw [hes]; simp)
      rw [← hroot]; exact ⟨nod, r, ep, hnd, hst⟩

end reth_trie_sparse.spec
