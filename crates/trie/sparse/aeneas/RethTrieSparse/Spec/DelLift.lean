import RethTrieSparse.Spec.DelCollapse

/-! # Lifting removal to the root

A deletion either keeps the parent, or collapses it and redirects its incoming edge.
The data and cache proofs use the same local edits, including reuse of the deleted slot. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

/-- Postcondition at the boundary of an update. Cache preservation is conditional so
the structural and map theorem does not require a valid initial cache. -/
def Deleted (a : Arena) (ac : Cursor) (base L : Nat) (P0 : List (Fin 16)) (t : ATrie)
    (b : Arena) (ac' : Cursor) (root' : Idx) : Prop :=
  b.nodes.val.length ≤ a.nodes.val.length + 1 ∧
  (CacheInv a ac.stack.val → CacheInv b ac'.stack.val) ∧
  ∃ t', LInv b root' base L P0 ac' t' ∧ Del t t' (ac.path.nibbles.drop base)

theorem deleted_of {a b : Arena} {ac ac' : Cursor} {root root' : Idx} {base L P0 t t'}
    (h : LInv a root base L P0 ac t) (hf : Forest b root') (hp : ac'.path = ac.path)
    (hi : SInv b root' base ac.path.nibbles ac'.stack.val)
    (hsub : Denotes b root' t') (hc : Canonical t') (hd : Del t t' (ac.path.nibbles.drop base))
    (hl : b.nodes.val.length ≤ a.nodes.val.length + 1)
    (hcache : CacheInv a ac.stack.val → CacheInv b ac'.stack.val) :
    Deleted a ac base L P0 t b ac' root' :=
  ⟨hl, hcache, t', ⟨hf.wf, hf.seek, hf.uniq, hf.nodup, hf.free, fun w s he => absurd he (hf.noE _ _),
    by rw [hp]; exact hi, by rw [hp]; exact h.pre, hsub, .inr hc, keysLen_del h.keys hd⟩, hd⟩

theorem Below.root_occ {a b : Arena} {root i : Idx} (h : Below a b i)
    (hf : ∀ p, ¬ ChildOf a p root.val) (hr : nodesView a root.val ≠ none)
    (hi : nodesView b i.val ≠ none) : nodesView b root.val ≠ none := by
  intro hn
  rcases h root.val (fun he => hr (he.symm.trans hn)) with hreach | hnone
  · rcases Relation.ReflTransGen.cases_tail hreach with he | ⟨p, -, hp⟩
    · exact hi (he ▸ hn)
    · exact hf _ hp
  · exact hr hnone

theorem same_head_delete {a b : Arena} {root : Idx} {ac : Cursor} {base L P0 t}
    (h : LInv a root base L P0 ac t) (hcan : Canonical t) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {g te g' te'} (ht : subtreeAt g a e.index = some te) (ht' : subtreeAt g' b e.index = some te')
    (hdel : Del te te' (ac.path.nibbles.drop e.path_len.val)) (hc : Canonical te')
    (hf : Forest b root) (hbelow : Below a b e.index) (hb : blindedView b = blindedView a)
    (hlen : b.nodes.val.length ≤ a.nodes.val.length + 1)
    (hcache : CacheInv a ac.stack.val → CacheInv b ac.stack.val) :
    Deleted a ac base L P0 t b ac root := by
  obtain ⟨f, hr⟩ := h.den
  have hhead : ∀ f0 t0, subtreeAt f0 a e.index = some t0 →
      ∃ f1 t1, subtreeAt f1 b e.index = some t1 ∧ Del t0 t1 (ac.path.nibbles.drop e.path_len.val) ∧
        (Canonical t0 → Canonical t1) := by
    intro f0 t0 h0; rw [subtreeAt_det h0 ht]
    exact ⟨g', te', ht', hdel, fun _ => hc⟩
  obtain ⟨r, rest, h0, hi, hp⟩ := h.sinv.bottom
  obtain ⟨es, hes⟩ := List.getLast?_eq_some_iff.mp hl
  have hchain := h.sinv.chain
  have hresult : SChain b ac.path.nibbles ac.stack.val ∧
      ∃ f' t', subtreeAt f' b root = some t' ∧ Del t t' (ac.path.nibbles.drop base) ∧ Canonical t' := by
    rw [hes] at hchain h0 ⊢
    cases es with
    | nil =>
      simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      subst root base
      rw [subtreeAt_det hr ht]; exact ⟨trivial, _, _, ht', hdel, hc⟩
    | cons y ys =>
      simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      subst root base
      have hk := keptAlong_of_below h.seekok h.uniq h.nodup hbelow ys y hchain f t hr
      obtain ⟨f', t', h1, h2, h3⟩ := lift_chain (v := fun _ => False) (a' := b)
        (fun _ _ h0 => by rw [hb]; exact h0) h.seekok h.nodup hhead ys y hchain hk
        (fun _ _ s => h.noE hcan _ s) f t hr
      exact ⟨SChain.kept _ hchain hk, _, _, h1, h2, h3 hcan⟩
  obtain ⟨hch, f', t', h1, h2, h3⟩ := hresult
  refine deleted_of h hf rfl ⟨hch, h.sinv.bottom, h.sinv.base_le, ?_⟩ ⟨f', h1⟩ h3 h2 hlen hcache
  rw [hes] at hch ⊢
  intro y hy
  rcases List.mem_append.mp hy with hy | hy
  · exact SChain.occ es hch y hy
  · simp at hy; subst y; exact subtreeAt_occ ht'

/-- The branch has two or more remaining children. No repointing is needed. -/
theorem pruned_multi {a b : Arena} {root : Idx} {ac : Cursor} {base L P0 t}
    (h : LInv a root base L P0 ac t) (hcan : Canonical t) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {j leaf n B B' x} (hp : Pruned a b e.index j leaf n B B' x) (hf : Forest b root)
    {g te} (ht : subtreeAt g a e.index = some te)
    {f ts} (hs : FullSlots b B' f ts)
    (ht' : subtreeAt (f + 1) b e.index = some (abstract.wrap (shortKeyOf n) (.branch ts)))
    (hd : Del te (abstract.wrap (shortKeyOf n) (.branch ts)) (ac.path.nibbles.drop e.path_len.val))
    (h2 : 2 ≤ popcount16 (maskOf B')) :
    Deleted a ac base L P0 t b ac root :=
  same_head_delete h hcan hl ht ht' hd (abstract.canonical_wrap (hs.canonical h2) rfl)
    hf hp.below hp.blind (by rw [hp.len]; omega) (hp.cache rfl h.uniq h.sinv.chain hl)

/-- The branch has just one remaining child. The collapse joins the short keys, preserving
canonical form, and the original leaf's deletion lifts through the redirected parent edge. -/
theorem pruned_unary {a b : Arena} {root : Idx} {ac : Cursor} {base L P0 t}
    (h : LInv a root base L P0 ac t) (hcan : Canonical t) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {j leaf n B B' x} (hp : Pruned a b e.index j leaf n B B' x) (hf : Forest b root)
    {g te} (ht : subtreeAt g a e.index = some te) (hkeys : KeysLen te (L - e.path_len.val))
    (hL : ac.path.nibbles.length = L) (hpl : e.path_len.val ≤ ac.path.nibbles.length)
    (hsk : (shortKeyOf n).length < 64) {f ts z c tc} (hs : Sole b B' f ts z c tc)
    (ht' : subtreeAt (f + 1) b e.index = some (abstract.wrap (shortKeyOf n) (.branch ts)))
    (hd : Del te (abstract.wrap (shortKeyOf n) (.branch ts)) (ac.path.nibbles.drop e.path_len.val))
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.collapse_branch b ac root none ⦃ r =>
      r.2.2.2.2 = none ∧ Deleted a ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 ⦄ := by
  obtain ⟨n', hbr, hsk'⟩ := hp.updated
  have hpc := hbr.child (c := c) (by simp [hs.children]) hs.tag
  have hdel : Del te (prependKey (shortKeyOf n' ++ [z]) tc) (ac.path.nibbles.drop e.path_len.val) :=
    Del.congr hd (by rw [hsk']; exact hs.mem _)
  have hc := prepend_canon (k := shortKeyOf n' ++ [z]) (by simp) hs.can
  have hk := keysLen_del hkeys hdel
  have h64 := ac.path.length_le
  obtain ⟨f0, hr⟩ := h.den
  have hbrRoot := hp.below.root_occ h.free (subtreeAt_ne_none hr) (subtreeAt_ne_none ht')
  refine collapse_branch_spec b hf.wf hf.seek root ac e hl hpl hbr hs (by rwa [hsk']) (by omega) hk
    (by rw [hp.len]; omega) _ ?_
  intro d flag hwd hprom hbd hlen
  have hfd : Forest d root := hprom.forest hf hwd hbrRoot (by simp) hbr.branch hpc
  obtain ⟨hbrd, hci, hcj⟩ := hprom.keep hbr hpc hf.seek ht'
  have hbelow := hp.promote_below hpc hprom
  have hrd : nodesView d root.val ≠ none :=
    hbelow.root_occ h.free (subtreeAt_ne_none hr) (by rw [hbrd.node]; simp)
  have hbd' := hbd.trans hp.blind
  have hsub : ∀ a'', BlindedLe a a'' → (∀ w, (Reach a e.index.val w ∨ nodesView a w = none) →
      nodesView a'' w = nodesView d w) → ∃ g', subtreeAt g' a'' c = some (prependKey (shortKeyOf n' ++ [z]) tc) := by
    intro a'' hblind hag
    exact hprom.denote hf.seek hs.sub a'' (fun _ _ hr' => hblind _ _ (by rw [hp.blind] at hr'; exact hr'))
      (fun w hw => hag _ (hp.embed hpc w hw))
  obtain ⟨_, hdsub⟩ := hsub d (fun _ _ hx => by rw [hbd']; exact hx) (fun _ _ => rfl)
  refine spec_mono (spec_and
    (replace_lift a h.seekok h.uniq h.nodup root base ac h.sinv e hl (fun _ _ s => h.noE hcan _ s)
      hr ht d c _ hwd hbd' hs.tag hbelow hsub hdel (fun _ => hc))
    (replace_sinv a h.seekok h.uniq h.nodup root base ac h.sinv e hl hr d c hwd hs.tag
      (subtreeAt_ne_none hdsub) hbelow hfd.noE)) ?_
  rintro ⟨ac', q, root'⟩ ⟨⟨hwq, g', t', hq, hdel', hc'⟩, hi, hpath, hlen', -, hrp, hm, hbq⟩
  simp only at hwq hq hi hpath hlen' hrp hm hbq ⊢
  refine ⟨hwq, ?_⟩
  intro a' hw' hv' hb' hl'
  have hrp' := hrp.drop hbrd hs.children hci hv'
  have trim : Trim d a' root root' e.index j c :=
    ⟨hfd, hw', branchIdx_step hbrd.node hbrd.idx, hbrd.child (by simp [hs.children]) hs.tag, hci, hcj, hrp'.localize⟩
  have hf' := trim.preserve
  have hag := agree_restrict hf'.seek hv' (trim.root_occ hrd)
  have ht' := subtreeAt_frame (fun _ _ hq => by rw [hb']; exact hq) hq hag
  refine ⟨trivial, deleted_of h hf' hpath (hi.agree hag) ⟨_, ht'⟩ (hc' hcan) hdel' ?_ ?_⟩
  · rw [hl', hlen', ← hp.len]; exact hlen
  · intro hcache
    obtain ⟨D, he⟩ := hp.promote_edit h.seekok h.uniq hcache.1 hpc hprom
    exact hrp'.cache h.uniq h.free he hcache h.sinv.chain hl hm
      (by rw [dropView_eq hci hcj]; exact hprom.dirty) (hb'.trans (hbq.trans hbd'))

end reth_trie_sparse.spec
