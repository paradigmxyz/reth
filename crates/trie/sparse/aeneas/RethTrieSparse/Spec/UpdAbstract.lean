import RethTrieSparse.Spec.RootSize

/-! # Leaf updates on the abstract trie

`Upd t t' k v`: t' holds the entries of t, with key k set to v. The arena proofs show each leaf
update turns the trie the root denotes into one related this way, slot by slot up the cursor
stack (upd_branch, upd_ext), from one of the base cases at the stack head. -/

namespace reth_trie_sparse.abstract

open EthLib.Base EthLib.Execution.Trie

theorem mem_entriesFrom_iff : ∀ (cs : List ATrie) (i : Nat) (p : List Nibble) (w : ByteArray),
    (p, w) ∈ entriesFrom i cs ↔
      ∃ (m : Nat) (c : ATrie) (r : List Nibble), cs[m]? = some c ∧ p = Fin.ofNat 16 (i + m) :: r ∧
        (r, w) ∈ c.entries
  | [], i, p, w => by simp [entriesFrom]
  | c :: cs, i, p, w => by
    rw [entriesFrom, List.mem_append, mem_entriesFrom_iff cs (i + 1)]
    constructor
    · rintro (h | ⟨m, c', r, hc, rfl, hr⟩)
      · obtain ⟨⟨r, w'⟩, hr, he⟩ := List.mem_map.mp h
        simp only [Prod.mk.injEq] at he
        obtain ⟨rfl, rfl⟩ := he
        exact ⟨0, c, r, rfl, by simp, hr⟩
      · exact ⟨m + 1, c', r, by simpa using hc, by rw [show i + (m + 1) = i + 1 + m by omega], hr⟩
    · rintro ⟨m, c', r, hc, rfl, hr⟩
      cases m with
      | zero =>
        simp only [List.getElem?_cons_zero, Option.some.injEq] at hc
        subst hc
        exact Or.inl (List.mem_map.mpr ⟨(r, w), hr, by simp⟩)
      | succ m =>
        exact Or.inr ⟨m, c', r, by simpa using hc, by rw [show i + 1 + m = i + (m + 1) by omega], hr⟩

theorem mem_branch_iff {cs : List ATrie} (hlen : cs.length = 16) (p : List Nibble) (w : ByteArray) :
    (p, w) ∈ (ATrie.branch cs).entries ↔
      ∃ (n : Nibble) (c : ATrie) (r : List Nibble), cs[n.val]? = some c ∧ p = n :: r ∧ (r, w) ∈ c.entries := by
  rw [entries_branch, mem_entriesFrom_iff]
  constructor
  · rintro ⟨m, c, r, hc, rfl, hr⟩
    have hm : m < 16 := by
      have := (List.getElem?_eq_some_iff.mp hc).1; omega
    exact ⟨⟨m, hm⟩, c, r, hc, by simp [Fin.ofNat, Nat.mod_eq_of_lt hm], hr⟩
  · rintro ⟨n, c, r, hc, rfl, hr⟩
    exact ⟨n.val, c, r, hc, by simp, hr⟩

theorem mem_ext_iff (k : List Nibble) (c : ATrie) (p : List Nibble) (w : ByteArray) :
    (p, w) ∈ (ATrie.ext k c).entries ↔ ∃ r, p = k ++ r ∧ (r, w) ∈ c.entries := by
  rw [entries_ext]
  constructor
  · intro h
    obtain ⟨⟨r, w'⟩, hr, he⟩ := List.mem_map.mp h
    simp only [Prod.mk.injEq] at he
    obtain ⟨rfl, rfl⟩ := he
    exact ⟨r, rfl, hr⟩
  · rintro ⟨r, rfl, hr⟩
    exact List.mem_map.mpr ⟨(r, w), hr, rfl⟩

/-- How the entries change at one key. The predicate describes exactly the new values there:
equality with the written bytes for an upsert, false for a deletion. -/
def Change (t t' : ATrie) (k : List Nibble) (atKey : ByteArray → Prop) : Prop :=
  ∀ p w, (p, w) ∈ t'.entries ↔ (p = k ∧ atKey w) ∨ (p ≠ k ∧ (p, w) ∈ t.entries)

def Upd (t t' : ATrie) (k : List Nibble) (v : ByteArray) : Prop := Change t t' k (· = v)

def Del (t t' : ATrie) (k : List Nibble) : Prop := Change t t' k (fun _ => False)

theorem del_iff {t t' : ATrie} {k : List Nibble} :
    Del t t' k ↔ ∀ p w, (p, w) ∈ t'.entries ↔ p ≠ k ∧ (p, w) ∈ t.entries := by
  simp [Del, Change]

theorem upd_ext {c c' : ATrie} {k : List Nibble} {v : ByteArray → Prop} (h : Change c c' k v) (K : List Nibble) :
    Change (.ext K c) (.ext K c') (K ++ k) v := by
  intro p w
  rw [mem_ext_iff, mem_ext_iff]
  constructor
  · rintro ⟨r, rfl, hr⟩
    rcases (h r w).mp hr with ⟨rfl, hw⟩ | ⟨hne, hr⟩
    · exact Or.inl ⟨rfl, hw⟩
    · exact Or.inr ⟨fun he => hne (List.append_cancel_left he), r, rfl, hr⟩
  · rintro (⟨rfl, hw⟩ | ⟨hne, r, rfl, hr⟩)
    · exact ⟨k, rfl, (h k w).mpr (Or.inl ⟨rfl, hw⟩)⟩
    · exact ⟨r, rfl, (h r w).mpr (Or.inr ⟨fun he => hne (by rw [he]), hr⟩)⟩

theorem upd_branch {cs : List ATrie} (hlen : cs.length = 16) {n : Nibble} {c c' : ATrie}
    (hc : cs[n.val]? = some c) {k : List Nibble} {v : ByteArray → Prop} (h : Change c c' k v) :
    Change (.branch cs) (.branch (cs.set n.val c')) (n :: k) v := by
  intro p w
  rw [mem_branch_iff (by simpa using hlen), mem_branch_iff hlen]
  constructor
  · rintro ⟨m, d, r, hd, rfl, hr⟩
    by_cases hmn : m = n
    · subst hmn
      rw [List.getElem?_set_self (by rw [hlen]; exact m.isLt)] at hd
      cases hd
      rcases (h r w).mp hr with ⟨rfl, hw⟩ | ⟨hne, hr⟩
      · exact Or.inl ⟨rfl, hw⟩
      · exact Or.inr ⟨fun he => hne (List.cons.inj he).2, m, c, r, hc, rfl, hr⟩
    · rw [List.getElem?_set_ne (fun he => hmn (Fin.ext he.symm))] at hd
      exact Or.inr ⟨fun he => hmn (List.cons.inj he).1, m, d, r, hd, rfl, hr⟩
  · rintro (⟨rfl, hw⟩ | ⟨hne, m, d, r, hd, rfl, hr⟩)
    · exact ⟨n, c', k, List.getElem?_set_self (by rw [hlen]; exact n.isLt), rfl,
        (h k w).mpr (Or.inl ⟨rfl, hw⟩)⟩
    · by_cases hmn : m = n
      · subst hmn
        rw [hc] at hd
        cases hd
        exact ⟨m, c', r, List.getElem?_set_self (by rw [hlen]; exact m.isLt), rfl,
          (h r w).mpr (Or.inr ⟨fun he => hne (by rw [he]), hr⟩)⟩
      · exact ⟨m, d, r, by rw [List.getElem?_set_ne (fun he => hmn (Fin.ext he.symm))]; exact hd, rfl, hr⟩

theorem upd_empty (k : List Nibble) (v : ByteArray) : Upd .empty (.leaf k v) k v := by
  intro p w
  simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq, List.not_mem_nil, and_false, or_false]

theorem upd_leaf (k : List Nibble) (v0 v : ByteArray) : Upd (.leaf k v0) (.leaf k v) k v := by
  intro p w
  simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq]
  constructor
  · intro h; exact Or.inl h
  · rintro (h | ⟨hne, h, -⟩)
    · exact h
    · exact absurd h hne

/-- An extension with key k over t, or t itself when k is empty. -/
def wrap (k : List Nibble) (t : ATrie) : ATrie := if k = [] then t else .ext k t

theorem mem_wrap_iff (k : List Nibble) (t : ATrie) (p : List Nibble) (w : ByteArray) :
    (p, w) ∈ (wrap k t).entries ↔ ∃ r, p = k ++ r ∧ (r, w) ∈ t.entries := by
  unfold wrap
  split
  · subst k; simp
  · exact mem_ext_iff k t p w

/-- The branch with children x at a and y at b. -/
def twoBranch (a : Nibble) (x : ATrie) (b : Nibble) (y : ATrie) : ATrie :=
  .branch (((List.replicate 16 ATrie.empty).set a.val x).set b.val y)

theorem mem_twoBranch_iff {a b : Nibble} (hab : a ≠ b) (x y : ATrie) (p : List Nibble) (w : ByteArray) :
    (p, w) ∈ (twoBranch a x b y).entries ↔
      (∃ r, p = a :: r ∧ (r, w) ∈ x.entries) ∨ (∃ r, p = b :: r ∧ (r, w) ∈ y.entries) := by
  unfold twoBranch
  rw [mem_branch_iff (by simp)]
  constructor
  · rintro ⟨m, d, r, hd, rfl, hr⟩
    by_cases hmb : m = b
    · subst hmb
      rw [List.getElem?_set_self (by simp)] at hd
      cases hd
      exact Or.inr ⟨r, rfl, hr⟩
    · rw [List.getElem?_set_ne (fun he => hmb (Fin.ext he.symm))] at hd
      by_cases hma : m = a
      · subst hma
        rw [List.getElem?_set_self (by simp)] at hd
        cases hd
        exact Or.inl ⟨r, rfl, hr⟩
      · rw [List.getElem?_set_ne (fun he => hma (Fin.ext he.symm)), List.getElem?_replicate] at hd
        simp only [m.isLt, ite_true, Option.some.injEq] at hd
        subst hd
        simp [ATrie.entries] at hr
  · rintro (⟨r, rfl, hr⟩ | ⟨r, rfl, hr⟩)
    · refine ⟨a, x, r, ?_, rfl, hr⟩
      rw [List.getElem?_set_ne (fun he => hab (Fin.ext he.symm)), List.getElem?_set_self (by simp)]
    · exact ⟨b, y, r, List.getElem?_set_self (by simp), rfl, hr⟩

/-- Splitting a leaf: the new key k leaves the old key k0 at nibble position pre.length. -/
theorem upd_split_leaf {pre s0 s : List Nibble} {a b : Nibble} (hab : a ≠ b) (v0 v : ByteArray) :
    Upd (.leaf (pre ++ a :: s0) v0) (wrap pre (twoBranch a (.leaf s0 v0) b (.leaf s v))) (pre ++ b :: s) v := by
  intro p w
  rw [mem_wrap_iff]
  simp only [mem_twoBranch_iff hab, ATrie.entries, List.mem_singleton, Prod.mk.injEq]
  constructor
  · rintro ⟨r, rfl, (⟨r', rfl, rfl, rfl⟩ | ⟨r', rfl, rfl, rfl⟩)⟩
    · refine Or.inr ⟨fun he => hab ?_, rfl, rfl⟩
      have := List.append_cancel_left he
      exact (List.cons.inj this).1
    · exact Or.inl ⟨rfl, rfl⟩
  · rintro (⟨rfl, rfl⟩ | ⟨-, rfl, rfl⟩)
    · exact ⟨b :: s, rfl, Or.inr ⟨s, rfl, rfl, rfl⟩⟩
    · exact ⟨a :: s0, rfl, Or.inl ⟨s0, rfl, rfl, rfl⟩⟩

/-- Splitting an extension: the new key k leaves the extension key at nibble position pre.length. -/
theorem upd_split_ext {pre s0 s : List Nibble} {a b : Nibble} (hab : a ≠ b) (c : ATrie) (v : ByteArray) :
    Upd (.ext (pre ++ a :: s0) c) (wrap pre (twoBranch a (wrap s0 c) b (.leaf s v))) (pre ++ b :: s) v := by
  intro p w
  rw [mem_wrap_iff, mem_ext_iff]
  simp only [mem_twoBranch_iff hab, mem_wrap_iff, ATrie.entries, List.mem_singleton, Prod.mk.injEq]
  constructor
  · rintro ⟨r, rfl, (⟨r', rfl, r'', rfl, hr⟩ | ⟨r', rfl, rfl, rfl⟩)⟩
    · refine Or.inr ⟨fun he => hab ?_, r'', by simp, hr⟩
      have := List.append_cancel_left he
      exact (List.cons.inj this).1
    · exact Or.inl ⟨rfl, rfl⟩
  · rintro (⟨rfl, rfl⟩ | ⟨-, r, rfl, hr⟩)
    · exact ⟨b :: s, rfl, Or.inr ⟨s, rfl, rfl, rfl⟩⟩
    · exact ⟨a :: (s0 ++ r), by simp, Or.inl ⟨s0 ++ r, rfl, r, rfl, hr⟩⟩

/-! ## Canonical form and key lengths across an update -/

theorem Canonical.isNode {t : ATrie} (ht : Canonical t) :
    (fun c : ATrie => c matches .leaf .. | .ext .. | .branch ..) t = true := by
  cases ht <;> rfl

theorem filter_length_set_le (p : ATrie → Bool) {x : ATrie} (hx : p x = true) :
    ∀ (l : List ATrie) (i : Nat), (l.filter p).length ≤ ((l.set i x).filter p).length
  | [], _ => by simp
  | y :: l, 0 => by
    simp only [List.set_cons_zero, List.filter_cons, hx, ite_true, List.length_cons]
    split <;> simp
  | y :: l, i + 1 => by
    simp only [List.set_cons_succ, List.filter_cons]
    have := filter_length_set_le p hx l i
    split <;> simp [this]

theorem filter_length_set_add (p : ATrie → Bool) {x y : ATrie} (hx : p x = true) (hy : p y = false) :
    ∀ (l : List ATrie) (i : Nat), l[i]? = some y →
      ((l.set i x).filter p).length = (l.filter p).length + 1
  | [], _, h => by simp at h
  | z :: l, 0, h => by
    simp only [List.getElem?_cons_zero, Option.some.injEq] at h
    subst h
    simp [hx, hy]
  | z :: l, i + 1, h => by
    simp only [List.getElem?_cons_succ] at h
    simp only [List.set_cons_succ, List.filter_cons]
    have := filter_length_set_add p hx hy l i h
    split <;> simp [this]

theorem canonical_wrap {k : List Nibble} {t : ATrie} (ht : Canonical t) (hb : t.isBranch = true) :
    Canonical (wrap k t) := by
  unfold wrap
  split
  · exact ht
  · exact .ext (by assumption) hb ht

theorem canonical_set {cs : List ATrie} (ht : Canonical (.branch cs)) (i : Nat) {c' : ATrie}
    (hc : Canonical c') : Canonical (.branch (cs.set i c')) := by
  cases ht with
  | branch hlen h2 hall =>
    refine .branch (by simp [hlen]) (le_trans h2 (filter_length_set_le _ hc.isNode _ _)) ?_
    intro d hd hne
    rcases List.mem_or_eq_of_mem_set hd with hd | rfl
    · exact hall d hd hne
    · exact hc

theorem canonical_ext_set {K : List Nibble} {c c' : ATrie} (ht : Canonical (.ext K c)) (hc : Canonical c')
    (hb : c'.isBranch = true) : Canonical (.ext K c') := by
  cases ht with
  | ext hk _ _ => exact .ext hk hb hc

theorem canonical_twoBranch {a b : Nibble} (hab : a ≠ b) {x y : ATrie} (hx : Canonical x)
    (hy : Canonical y) : Canonical (twoBranch a x b y) := by
  unfold twoBranch
  refine .branch (by simp) ?_ ?_
  · have key : ∀ p : ATrie → Bool, p x = true → p y = true → p .empty = false →
        2 ≤ ((((List.replicate 16 ATrie.empty).set a.val x).set b.val y).filter p).length := by
      intro p px py pe
      rw [filter_length_set_add p py pe _ _
          (by rw [List.getElem?_set_ne (fun he => hab (Fin.ext he)), List.getElem?_replicate_of_lt b.isLt]),
        filter_length_set_add p px pe _ _ (by rw [List.getElem?_replicate_of_lt a.isLt])]
      omega
    exact key _ hx.isNode hy.isNode rfl
  · intro c hc hne
    rcases List.mem_or_eq_of_mem_set hc with hc | rfl
    · rcases List.mem_or_eq_of_mem_set hc with hc | rfl
      · exact absurd (List.eq_of_mem_replicate hc) hne
      · exact hx
    · exact hy

theorem keysLen_upd {t t' : ATrie} {k : List Nibble} {v : ByteArray} {n : Nat} (h : Upd t t' k v)
    (ht : KeysLen n t) (hk : k.length = n) : KeysLen n t' := by
  rintro ⟨p, w⟩ hm
  rcases (h p w).mp hm with ⟨rfl, rfl⟩ | ⟨_, hm⟩
  · exact hk
  · exact ht _ hm

/-- With distinct keys on both sides, an update is the old entries without key k, plus (k, v). -/
theorem upd_perm {t t' : ATrie} {k : List Nibble} {v : ByteArray} (h : Upd t t' k v)
    (ht : (t.entries.map Prod.fst).Nodup) (ht' : (t'.entries.map Prod.fst).Nodup) :
    t'.entries.Perm ((k, v) :: t.entries.filter (fun e => e.1 ≠ k)) := by
  have hn : ((k, v) :: t.entries.filter (fun e => e.1 ≠ k)).Nodup := by
    refine List.nodup_cons.mpr ⟨fun hm => ?_, (List.Nodup.of_map Prod.fst ht).filter _⟩
    have := (List.mem_filter.mp hm).2
    simp at this
  rw [List.perm_ext_iff_of_nodup (List.Nodup.of_map Prod.fst ht') hn]
  rintro ⟨p, w⟩
  rw [h p w, List.mem_cons, List.mem_filter]
  simp only [Prod.mk.injEq, decide_eq_true_eq, ne_eq]
  constructor
  · rintro (h | ⟨hp, hm⟩)
    · exact Or.inl h
    · exact Or.inr ⟨hm, hp⟩
  · rintro (h | ⟨hm, hp⟩)
    · exact Or.inl h
    · exact Or.inr ⟨hp, hm⟩

end reth_trie_sparse.abstract
