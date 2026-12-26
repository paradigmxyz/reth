module

public import RethTrieSparse.Spec.Abstract
public import EthLib.Execution.Proofs.Trie.Order
public import EthLib.Serialization.Proofs.Rlp.Loops

/-! # The abstract trie and EthLib's root

A canonical `ATrie` (`Spec/Abstract.lean`) gives, under any prefix, the node of EthLib's
`patricialize` for its entries: the same RLP, and the same reference in its parent. So its root
hash is EthLib's `root` of any trie whose prepared entries are a permutation of its entries.

RLP fails only for payloads of `2^64` bytes or more. The main equalities are stated on
`Except`, so they hold whether or not the encodings succeed: `patricialize` meets the same
failures, in the same order, as `ATrie.enc`. -/

@[expose] public section

namespace reth_trie_sparse.abstract

open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

/-! ## Encodings -/

theorem encode_bytes_eq (data : ByteArray) : encode (.bytes data) = encodeBytes data := by
  rw [encode]

theorem encode_list_eq (items : List Item) : encode (.list items) = joinEncodings items >>= listEnc := by
  rw [encode]; rfl

theorem encode_empty_bytes : encode (.bytes .empty) = .ok ⟨#[0x80]⟩ := by rfl

theorem joinEncodings_append_single (x : Item) : ∀ l : List Item,
    joinEncodings (l ++ [x]) = (do let a ← joinEncodings l; let b ← encode x; return a ++ b)
  | [] => by
    rw [List.nil_append, joinEncodings_cons]
    cases encode x <;> simp [joinEncodings, bind, Except.bind, pure, Except.pure]
  | y :: l => by
    rw [List.cons_append, joinEncodings_cons, joinEncodings_cons, joinEncodings_append_single x l]
    cases encode y <;> cases joinEncodings l <;> cases encode x <;>
      simp [bind, Except.bind, pure, Except.pure, ByteArray.append_assoc]

theorem joinEncodings_two (a b : Item) :
    joinEncodings [a, b] = (do let x ← encode a; let y ← encode b; return x ++ y) := by
  rw [show [a, b] = [a] ++ [b] from rfl, joinEncodings_append_single, joinEncodings_cons]
  cases encode a <;> cases encode b <;> simp [joinEncodings, bind, Except.bind, pure, Except.pure]

theorem encode_hash_bytes (e : ByteArray) :
    encode (.bytes ⟨(keccak e).toArray⟩) = .ok (⟨#[0xa0]⟩ ++ ⟨(keccak e).toArray⟩) := by
  have hs : (⟨(keccak e).toArray⟩ : ByteArray).size = 32 := by simp [ByteArray.size]
  rw [encode_bytes_eq]
  unfold encodeBytes isSingleLowByte
  simp only [hs]
  rfl

/-- Holding a node in its parent, then encoding what is held, is `refOf` of its encoding. -/
theorem encodeInternalNode_bind_encode (node : Option InternalNode) :
    (encodeInternalNode keccak node >>= encode) = refOf <$> encode (unencoded node) := by
  rw [encodeInternalNode_eq]
  cases h : encode (unencoded node) with
  | error e => rfl
  | ok e =>
    by_cases hs : e.size < 32
    · simp only [bind, Except.bind, hs, ↓reduceIte, pure, Except.pure, Functor.map, Except.map,
        refOf]
      exact h
    · simp only [bind, Except.bind, hs, ↓reduceIte, pure, Except.pure, Functor.map, Except.map,
        refOf]
      exact encode_hash_bytes e

/-- What a parent holds always encodes. -/
theorem encode_of_encodeInternalNode {node : Option InternalNode} {held : Item}
    (h : encodeInternalNode keccak node = .ok held) : ∃ e, encode held = .ok e := by
  rw [encodeInternalNode_eq] at h
  cases he : encode (unencoded node) with
  | error err => rw [he] at h; cases h
  | ok e =>
    rw [he] at h
    by_cases hs : e.size < 32
    · simp only [hs, ↓reduceIte, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
      subst h; exact ⟨e, he⟩
    · simp only [hs, ↓reduceIte, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
      subst h; exact ⟨_, encode_hash_bytes e⟩

/-! ## The abstract trie -/

theorem entries_ext (k : List Nibble) (c : ATrie) :
    (ATrie.ext k c).entries = c.entries.map fun e => (k ++ e.1, e.2) := by
  rw [ATrie.entries]

theorem entries_branch (cs : List ATrie) : (ATrie.branch cs).entries = entriesFrom 0 cs := by
  rw [ATrie.entries]

/-- A revealed node's reference is `refOf` of its RLP. -/
theorem ref_eq_of_canonical {t : ATrie} (ht : Canonical t) : t.ref = refOf <$> t.enc := by
  cases ht with
  | leaf _ => rw [ATrie.ref, ATrie.enc]
  | @ext k c _ _ _ => rw [ATrie.ref, ATrie.enc]; cases c.ref <;> rfl
  | @branch cs _ _ _ => rw [ATrie.ref, ATrie.enc]; cases refsOf cs <;> rfl

/-- From the RLP of a node to its reference. -/
theorem ref_of_enc {t : ATrie} (p : Except RlpError (Option InternalNode))
    (hA : (p >>= fun r => encode (unencoded r)) = t.enc) (hr : t.ref = refOf <$> t.enc) :
    (p >>= fun r => do let held ← encodeInternalNode keccak r; encode held) = t.ref := by
  rw [hr, ← hA]
  cases p with
  | error e => rfl
  | ok r => exact encodeInternalNode_bind_encode r

theorem val_ofNat {i : Nat} (h : i < 16) : (Fin.ofNat 16 i).val = i := by
  rw [Fin.val_ofNat]; omega

theorem mem_entriesFrom_head : ∀ (cs : List ATrie) (i : Nat), i + cs.length ≤ 16 →
    ∀ e ∈ entriesFrom i cs, ∃ n : Nibble, e.1.head? = some n ∧ i ≤ n.val
  | [], _, _, e, he => by rw [entriesFrom] at he; cases he
  | c :: cs, i, hlen, e, he => by
    rw [entriesFrom, List.mem_append] at he
    simp only [List.length_cons] at hlen
    rcases he with he | he
    · obtain ⟨e', -, rfl⟩ := List.mem_map.mp he
      exact ⟨Fin.ofNat 16 i, rfl, Nat.le_of_eq (val_ofNat (by omega)).symm⟩
    · obtain ⟨n, hn, hi⟩ := mem_entriesFrom_head cs (i + 1) (by omega) e he
      exact ⟨n, hn, by omega⟩

theorem entriesFrom_ne_nil : ∀ (cs : List ATrie) (i : Nat) (c : ATrie), c ∈ cs → c.entries ≠ [] →
    entriesFrom i cs ≠ []
  | [], _, _, hc, _ => by cases hc
  | c' :: cs, i, c, hc, hne => by
    rw [entriesFrom]
    intro h
    rcases List.mem_cons.mp hc with rfl | hc
    · exact hne (List.map_eq_nil_iff.mp (List.append_eq_nil_iff.mp h).1)
    · exact entriesFrom_ne_nil cs (i + 1) c hc hne (List.append_eq_nil_iff.mp h).2

theorem two_heads (p : ATrie → Bool) : ∀ (cs : List ATrie) (i : Nat), i + cs.length ≤ 16 →
    (∀ c ∈ cs, p c = true → c.entries ≠ []) → 2 ≤ (cs.filter p).length →
    ∃ e1 ∈ entriesFrom i cs, ∃ e2 ∈ entriesFrom i cs, e1.1.head? ≠ e2.1.head?
  | [], _, _, _, h2 => by simp at h2
  | c :: cs, i, hlen, hp, h2 => by
    simp only [List.length_cons] at hlen
    by_cases hc : p c = true
    · rw [List.filter_cons_of_pos hc, List.length_cons] at h2
      obtain ⟨c', hc'⟩ := List.exists_mem_of_length_pos (by omega : 0 < (cs.filter p).length)
      obtain ⟨hc'mem, hpc'⟩ := List.mem_filter.mp hc'
      obtain ⟨e, he⟩ := List.exists_mem_of_ne_nil _ (hp c List.mem_cons_self hc)
      obtain ⟨f, hf⟩ := List.exists_mem_of_ne_nil _ (entriesFrom_ne_nil cs (i + 1) c' hc'mem
        (hp c' (List.mem_cons_of_mem _ hc'mem) hpc'))
      obtain ⟨n, hn, hni⟩ := mem_entriesFrom_head cs (i + 1) (by omega) f hf
      refine ⟨(Fin.ofNat 16 i :: e.1, e.2), ?_, f, ?_, ?_⟩
      · rw [entriesFrom]; exact List.mem_append_left _ (List.mem_map.mpr ⟨e, he, rfl⟩)
      · rw [entriesFrom]; exact List.mem_append_right _ hf
      · rw [hn]
        intro h
        simp only [List.head?_cons, Option.some.injEq] at h
        have := val_ofNat (i := i) (by omega)
        rw [h] at this
        omega
    · rw [List.filter_cons_of_neg hc] at h2
      obtain ⟨e1, h1, e2, h2', hne⟩ := two_heads p cs (i + 1) (by omega)
        (fun c hc => hp c (List.mem_cons_of_mem _ hc)) h2
      refine ⟨e1, ?_, e2, ?_, hne⟩ <;> rw [entriesFrom] <;> exact List.mem_append_right _ ‹_›

theorem Canonical.entries_ne_nil {t : ATrie} (ht : Canonical t) : t.entries ≠ [] := by
  induction ht with
  | leaf => simp [ATrie.entries]
  | @ext k c _ _ _ ih => rw [entries_ext]; simpa using ih
  | @branch cs hlen h2 hc ih =>
    obtain ⟨e1, h1, -⟩ := two_heads _ cs 0 (by omega)
      (fun c hcm hp => ih c hcm (by rintro rfl; simp at hp)) h2
    rw [entries_branch]; exact List.ne_nil_of_mem h1

/-- The entries of a canonical branch all start with a nibble, and two start with different ones. -/
theorem branch_heads {cs : List ATrie} (ht : Canonical (.branch cs)) :
    (∀ e ∈ (ATrie.branch cs).entries, ∃ n : Nibble, e.1.head? = some n) ∧
    ∃ e1 ∈ (ATrie.branch cs).entries, ∃ e2 ∈ (ATrie.branch cs).entries,
      e1.1.head? ≠ e2.1.head? := by
  cases ht with
  | branch hlen h2 hc =>
    rw [entries_branch]
    refine ⟨fun e he => ?_, two_heads _ cs 0 (by omega)
      (fun c hcm hp => (hc c hcm (by rintro rfl; simp at hp)).entries_ne_nil) h2⟩
    obtain ⟨n, hn, -⟩ := mem_entriesFrom_head cs 0 (by omega) e he
    exact ⟨n, hn⟩

theorem exists_cons_cons {α : Type} {l : List α} {a b : α} (ha : a ∈ l) (hb : b ∈ l) (hab : a ≠ b) :
    ∃ x y r, l = x :: y :: r := by
  match l, ha, hb with
  | [], ha, _ => cases ha
  | [x], ha, hb =>
    rw [List.mem_singleton] at ha hb
    exact absurd (ha.trans hb.symm) hab
  | x :: y :: r, _, _ => exact ⟨x, y, r, rfl⟩

theorem exists_other_head {l : List (List Nibble × ByteArray)}
    (h : ∃ e1 ∈ l, ∃ e2 ∈ l, e1.1.head? ≠ e2.1.head?) (a : Option Nibble) :
    ∃ e ∈ l, e.1.head? ≠ a := by
  obtain ⟨e1, h1, e2, h2, hne⟩ := h
  by_cases h : e1.1.head? = a
  · exact ⟨e2, h2, fun h' => hne (h.trans h'.symm)⟩
  · exact ⟨e1, h1, h⟩

theorem cpl_append (k a b : List Nibble) :
    commonPrefixLength (k ++ a) (k ++ b) = k.length + commonPrefixLength a b := by
  induction k with
  | nil => simp
  | cons x k ih => simp only [List.cons_append, commonPrefixLength, ↓reduceIte, ih, List.length_cons]; omega

theorem cpl_eq_zero {a b : List Nibble} (h : a.head? ≠ b.head?) : commonPrefixLength a b = 0 := by
  match a, b, h with
  | [], b, _ => cases b <;> rfl
  | _ :: _, [], _ => rfl
  | x :: _, y :: _, h =>
    simp only [List.head?_cons, ne_eq, Option.some.injEq] at h
    simp [commonPrefixLength, h]

theorem foldl_value_eq (level : Nat) : ∀ (l : List (List Nibble × ByteArray)) (s : ByteArray),
    (∀ e ∈ l, e.1.length ≠ level) →
    l.foldl (fun value (x : List Nibble × ByteArray) => if x.1.length = level then x.2 else value) s = s
  | [], _, _ => rfl
  | x :: l, s, h => by
    rw [List.foldl_cons]
    simp only [h x List.mem_cons_self, ↓reduceIte]
    exact foldl_value_eq level l s fun e he => h e (List.mem_cons_of_mem _ he)

/-! ## Unfolding `patricialize` -/

/-- `patricialize` is one step whose nested calls are `patricialize` again: the fuel
`longestPath + 1` never runs out. -/
theorem patricialize_unfold (hash : ByteArray → Hash32) (obj : List (List Nibble × ByteArray))
    (level : Nat) : patricialize hash obj level = patricializeStep hash (patricialize hash) obj level := by
  rw [patricialize_eq, patricializeAux_add_one]
  apply patricializeStep_congr
  · intro deeper hd _
    exact patricializeAux_eq_patricialize hash (by omega)
  · intro nibble
    exact patricializeAux_eq_patricialize hash
      (Nat.lt_of_le_of_lt (longestPath_filter_le obj _) (by omega))

theorem patricialize_nil (hash : ByteArray → Hash32) (level : Nat) :
    patricialize hash [] level = .ok none := by
  rw [patricialize_eq]; exact patricializeAux_nil hash _ level


/-- Two keys or more that share a run `k` after `level`: an extension over `k`. -/
theorem step_ext (hash : ByteArray → Hash32)
    (recurse : List (List Nibble × ByteArray) → Nat → Except RlpError (Option InternalNode))
    {obj : List (List Nibble × ByteArray)} {first second : List Nibble × ByteArray}
    {rest : List (List Nibble × ByteArray)} (hobj : obj = first :: second :: rest) (level : Nat)
    (k : List Nibble) (hk : k ≠ []) (htake : (first.1.drop level).take k.length = k)
    (hrun : obj.foldl (fun length (x : List Nibble × ByteArray) =>
        min length (commonPrefixLength (first.1.drop level) (x.1.drop level)))
        (first.1.drop level).length = k.length) :
    patricializeStep hash recurse obj level = (do
      let subnode ← encodeInternalNode hash (← recurse obj (level + k.length))
      return some (.extension k subnode)) := by
  subst hobj
  have hpos : 0 < k.length := List.length_pos_iff.mpr hk
  simp only [patricializeStep_cons_cons, hrun, hpos, ↓reduceIte, htake]

/-- Two keys or more with no common run and none ending at `level`: a branch with no value. -/
theorem step_branch (hash : ByteArray → Hash32)
    (recurse : List (List Nibble × ByteArray) → Nat → Except RlpError (Option InternalNode))
    {obj : List (List Nibble × ByteArray)} {first second : List Nibble × ByteArray}
    {rest : List (List Nibble × ByteArray)} (hobj : obj = first :: second :: rest) (level : Nat)
    (hrun : obj.foldl (fun length (x : List Nibble × ByteArray) =>
        min length (commonPrefixLength (first.1.drop level) (x.1.drop level)))
        (first.1.drop level).length = 0)
    (hlong : ∀ e ∈ obj, e.1.length ≠ level)
    (child : Nibble → List (List Nibble × ByteArray))
    (hchild : ∀ n : Nibble, obj.filter (fun x => decide (x.1[level]? = some n)) = child n) :
    patricializeStep hash recurse obj level = (do
      let subnodes ← mapMVector (fun n => do encodeInternalNode hash (← recurse (child n) (level + 1)))
        (List.finRange 16)
      return some (.branch (subnodes.cast (by simp)) .empty)) := by
  subst hobj
  simp only [patricializeStep_cons_cons, hrun, Nat.lt_irrefl, ↓reduceIte, hchild,
    foldl_value_eq level _ _ hlong]

/-! ## The children of a branch -/

/-- The child slot `n` of a branch, `empty` past the end. -/
def slot (cs : List ATrie) (n : Nibble) : ATrie := cs.getD n.val .empty

theorem slot_mem {cs : List ATrie} (hlen : cs.length = 16) (n : Nibble) : slot cs n ∈ cs := by
  unfold slot
  have := n.isLt
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem (by omega)]
  exact List.getElem_mem _

theorem finRange_map_slot {cs : List ATrie} (hlen : cs.length = 16) :
    (List.finRange 16).map (slot cs) = cs := by
  apply List.ext_getElem (by simp [hlen])
  intro i h1 h2
  simp [slot, List.getElem_finRange, List.getD_eq_getElem?_getD, List.getElem?_eq_getElem h2]

theorem filter_entriesFrom (n : Nibble) : ∀ (cs : List ATrie) (i : Nat), i + cs.length ≤ 16 →
    (entriesFrom i cs).filter (fun e => decide (e.1[0]? = some n)) =
      if i ≤ n.val then (cs.getD (n.val - i) .empty).entries.map (fun e => (n :: e.1, e.2)) else []
  | [], i, _ => by
    rw [entriesFrom]; split <;> simp [ATrie.entries]
  | c :: cs, i, hlen => by
    simp only [List.length_cons] at hlen
    rw [entriesFrom, List.filter_append, filter_entriesFrom n cs (i + 1) (by omega), List.filter_map]
    by_cases h1 : n.val = i
    · have hn : Fin.ofNat 16 i = n := Fin.ext (by rw [val_ofNat (by omega)]; omega)
      rw [hn]
      simp [Function.comp_def, h1, show ¬ i + 1 ≤ i by omega]
      rw [List.filter_eq_self.mpr fun _ _ => rfl]
    · have hn : Fin.ofNat 16 i ≠ n := fun h => h1 (by rw [← h, val_ofNat (by omega)])
      by_cases h2 : i + 1 ≤ n.val
      · rw [show n.val - i = (n.val - (i + 1)) + 1 by omega]
        simp [Function.comp_def, hn, h2, show i ≤ n.val by omega]
      · simp [Function.comp_def, hn, h2, show ¬ i ≤ n.val by omega]

/-- The keys of a branch at nibble `n` are the keys of its child slot `n`. -/
theorem filter_branch {cs : List ATrie} (hlen : cs.length = 16) (pre : List Nibble) (n : Nibble) :
    (((ATrie.branch cs).entries.map fun e => (pre ++ e.1, e.2)).filter
        fun x => decide (x.1[pre.length]? = some n)) =
      (slot cs n).entries.map fun e => ((pre ++ [n]) ++ e.1, e.2) := by
  rw [List.filter_map]
  have hp : ((fun x : List Nibble × ByteArray => decide (x.1[pre.length]? = some n)) ∘
      fun e : List Nibble × ByteArray => (pre ++ e.1, e.2)) = fun e => decide (e.1[0]? = some n) := by
    funext e; simp [List.getElem?_append_right]
  rw [hp, entries_branch, filter_entriesFrom n cs 0 (by omega)]
  simp [slot, List.map_map, Function.comp_def]

/-- Holding each child and encoding the held items gives the concatenated references. -/
theorem mapMVector_refs {α : Type} (g : α → Except RlpError Item) (F : α → ATrie)
    (hg : ∀ x, (g x >>= encode) = (F x).ref)
    (hd : ∀ x y, g x = .ok y → ∃ e, encode y = .ok e) :
    ∀ xs : List α, (mapMVector g xs >>= fun v => joinEncodings v.toList) = refsOf (xs.map F)
  | [] => rfl
  | x :: xs => by
    have ih := mapMVector_refs g F hg hd xs
    rw [List.map_cons, refsOf, ← hg x, ← ih]
    simp only [mapMVector]
    cases hx : g x with
    | error e => rfl
    | ok y =>
      obtain ⟨ey, hey⟩ := hd x y hx
      cases hm : mapMVector g xs with
      | error e => simp [bind, Except.bind, hey]
      | ok v =>
        simp only [bind, Except.bind, pure, Except.pure, hey]
        show joinEncodings (y :: v.toList) = _
        rw [joinEncodings_cons, hey]
        rfl

theorem branch_assemble {cs : List ATrie} (hlen : cs.length = 16)
    (g : Nibble → Except RlpError Item)
    (hg : ∀ n, (g n >>= encode) = (slot cs n).ref)
    (hd : ∀ n y, g n = .ok y → ∃ e, encode y = .ok e) (h16 : (List.finRange 16).length = 16) :
    ((do let subnodes ← mapMVector g (List.finRange 16)
         return some (InternalNode.branch (subnodes.cast h16) .empty)) >>=
      fun r => encode (unencoded r)) = (ATrie.branch cs).enc := by
  have hcomp := mapMVector_refs g (slot cs) hg hd (List.finRange 16)
  rw [finRange_map_slot hlen] at hcomp
  rw [ATrie.enc, ← hcomp]
  cases mapMVector g (List.finRange 16) with
  | error e => rfl
  | ok v =>
    show encode (.list ((v.cast h16).toList ++ [.bytes .empty])) = (joinEncodings v.toList >>= branchEnc)
    rw [encode_list_eq, Vector.toList_cast, joinEncodings_append_single, encode_empty_bytes]
    cases joinEncodings v.toList <;> rfl

theorem ext_assemble (k : List Nibble) (c : ATrie) (p : Except RlpError (Option InternalNode))
    (hA : (p >>= fun r => encode (unencoded r)) = c.enc) (hr : c.ref = refOf <$> c.enc) :
    ((do let subnode ← encodeInternalNode keccak (← p); return some (InternalNode.extension k subnode)) >>=
      fun r => encode (unencoded r)) = (ATrie.ext k c).enc := by
  have hB := ref_of_enc p hA hr
  rw [ATrie.enc, ← hB]
  cases p with
  | error e => rfl
  | ok r =>
    show ((encodeInternalNode keccak r >>= fun subnode => pure (some (InternalNode.extension k subnode))) >>=
      fun r => encode (unencoded r)) = (encodeInternalNode keccak r >>= encode) >>= fun x => extEnc k x
    cases h : encodeInternalNode keccak r with
    | error e => rfl
    | ok sub =>
      obtain ⟨y, hy⟩ := encode_of_encodeInternalNode h
      show encode (.list [.bytes (nibbleListToCompact k false), sub]) = (encode sub >>= extEnc k)
      rw [encode_list_eq, joinEncodings_two, hy, encode_bytes_eq]
      show _ = extEnc k y
      unfold extEnc
      cases encodeBytes (nibbleListToCompact k false) <;> rfl

theorem isSome_of_bind_some {α : Type} {x : Except RlpError α} {f : α → InternalNode}
    {r : Option InternalNode} (h : (x >>= fun a => pure (some (f a))) = .ok r) : r.isSome := by
  cases x with
  | error e => cases h
  | ok a => cases h; rfl

theorem isSome_ext {p : Except RlpError (Option InternalNode)} {k : List Nibble} {r : Option InternalNode}
    (h : (do let subnode ← encodeInternalNode keccak (← p); return some (InternalNode.extension k subnode)) = .ok r) :
    r.isSome := by
  cases p with
  | error e => cases h
  | ok c =>
    change (encodeInternalNode keccak c >>= fun s => pure (some (InternalNode.extension k s))) = _ at h
    exact isSome_of_bind_some h

theorem encode_of_bind {p : Except RlpError (Option InternalNode)} {y : Item}
    (h : (p >>= fun r => encodeInternalNode keccak r) = .ok y) : ∃ e, encode y = .ok e := by
  cases p with
  | error e => cases h
  | ok r => exact encode_of_encodeInternalNode h


theorem foldl_min_le_mem {α : Type} (f : α → Nat) {l : List α} {x : α} (hx : x ∈ l) (s : Nat) :
    l.foldl (fun length entry => min length (f entry)) s ≤ f x :=
  ((le_foldl_min_iff f _ l s).mp (Nat.le_refl _)).2 x hx

/-! ## The node theorem -/

/-- Under a prefix `pre`, `patricialize` on the entries of a canonical node gives a node with the
same RLP, failing exactly when that RLP fails. -/
theorem patricialize_canonical {t : ATrie} (ht : Canonical t) : ∀ pre : List Nibble,
    (patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length >>=
        fun r => encode (unencoded r)) = t.enc ∧
    ∀ r, patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length = .ok r →
      r.isSome := by
  induction ht with
  | @leaf k v _ =>
    intro pre
    have h : patricialize keccak ((ATrie.leaf k v).entries.map fun e => (pre ++ e.1, e.2)) pre.length
        = .ok (some (.leaf k v)) := by
      rw [patricialize_unfold]
      simp only [ATrie.entries, List.map_cons, List.map_nil]
      rw [patricializeStep_singleton, List.drop_left]
    rw [h]
    exact ⟨rfl, fun r hr => by cases hr; rfl⟩
  | @ext k c hk hb hc ih =>
    intro pre
    obtain ⟨cs, rfl⟩ : ∃ cs, c = .branch cs := by
      cases c <;> simp [ATrie.isBranch] at hb ⊢
    obtain ⟨-, e1, h1, e2, h2, hne⟩ := branch_heads hc
    obtain ⟨a, b, r, hE⟩ := exists_cons_cons h1 h2 (fun h => hne (by rw [h]))
    have hobj : ((ATrie.ext k (.branch cs)).entries.map fun e => (pre ++ e.1, e.2)) =
        (ATrie.branch cs).entries.map fun e => ((pre ++ k) ++ e.1, e.2) := by
      rw [entries_ext, List.map_map]
      apply List.map_congr_left
      intro e _
      simp
    have hd : ∀ e : List Nibble × ByteArray, ((pre ++ k) ++ e.1).drop pre.length = k ++ e.1 := by
      intro e; rw [List.append_assoc, List.drop_left]
    have hrun : ((ATrie.branch cs).entries.map fun e => ((pre ++ k) ++ e.1, e.2)).foldl
        (fun length (x : List Nibble × ByteArray) =>
          min length (commonPrefixLength (((pre ++ k) ++ a.1, a.2).1.drop pre.length)
            (x.1.drop pre.length)))
        (((pre ++ k) ++ a.1, a.2).1.drop pre.length).length = k.length := by
      apply Nat.le_antisymm
      · obtain ⟨e, he, hne'⟩ := exists_other_head ⟨e1, h1, e2, h2, hne⟩ a.1.head?
        have hmem : ((pre ++ k) ++ e.1, e.2) ∈
            (ATrie.branch cs).entries.map fun e => ((pre ++ k) ++ e.1, e.2) :=
          List.mem_map.mpr ⟨e, he, rfl⟩
        refine Nat.le_trans (foldl_min_le_mem _ hmem _) ?_
        simp only [hd, cpl_append, cpl_eq_zero (Ne.symm hne')]
        omega
      · rw [le_foldl_min_iff]
        refine ⟨by simp only [hd, List.length_append]; omega, fun x hx => ?_⟩
        obtain ⟨e, -, rfl⟩ := List.mem_map.mp hx
        simp only [hd, cpl_append]; omega
    have hstep := step_ext keccak (patricialize keccak) (first := ((pre ++ k) ++ a.1, a.2))
      (by rw [hE]; rfl) pre.length k hk (by simp only [hd, List.take_left]) hrun
    rw [hobj, patricialize_unfold, hstep]
    have hlen : pre.length + k.length = (pre ++ k).length := by simp
    rw [hlen]
    obtain ⟨hA, -⟩ := ih (pre ++ k)
    exact ⟨ext_assemble k _ _ hA (ref_eq_of_canonical hc), fun r hr => isSome_ext hr⟩
  | @branch cs hlen h2 hc ih =>
    intro pre
    have hcan : Canonical (.branch cs) := Canonical.branch hlen h2 hc
    obtain ⟨hheads, e1, h1, e2, h2', hne⟩ := branch_heads hcan
    obtain ⟨a, b, r, hE⟩ := exists_cons_cons h1 h2' (fun h => hne (by rw [h]))
    have hrun : ((ATrie.branch cs).entries.map fun e => (pre ++ e.1, e.2)).foldl
        (fun length (x : List Nibble × ByteArray) =>
          min length (commonPrefixLength ((pre ++ a.1, a.2).1.drop pre.length) (x.1.drop pre.length)))
        ((pre ++ a.1, a.2).1.drop pre.length).length = 0 := by
      obtain ⟨e, he, hne'⟩ := exists_other_head ⟨e1, h1, e2, h2', hne⟩ a.1.head?
      have hmem : (pre ++ e.1, e.2) ∈ (ATrie.branch cs).entries.map fun e => (pre ++ e.1, e.2) :=
        List.mem_map.mpr ⟨e, he, rfl⟩
      refine Nat.le_antisymm (Nat.le_trans (foldl_min_le_mem _ hmem _) ?_) (Nat.zero_le _)
      simp only [List.drop_left, cpl_eq_zero (Ne.symm hne')]
      exact Nat.le_refl _
    have hlong : ∀ x ∈ (ATrie.branch cs).entries.map (fun e => (pre ++ e.1, e.2)),
        x.1.length ≠ pre.length := by
      intro x hx
      obtain ⟨e, he, rfl⟩ := List.mem_map.mp hx
      obtain ⟨n, hn⟩ := hheads e he
      have hne : e.1 ≠ [] := by intro h; rw [h] at hn; cases hn
      have := List.length_pos_iff.mpr hne
      simp only [List.length_append]; omega
    have hstep := step_branch keccak (patricialize keccak) (first := (pre ++ a.1, a.2))
      (by rw [hE]; rfl) pre.length hrun hlong
      (fun n => (slot cs n).entries.map fun e => ((pre ++ [n]) ++ e.1, e.2)) (filter_branch hlen pre)
    rw [patricialize_unfold, hstep]
    refine ⟨branch_assemble hlen _ ?_ (fun n y hy => encode_of_bind hy) _,
      fun _ hr => isSome_of_bind_some hr⟩
    intro n
    rw [bind_assoc]
    by_cases hs : slot cs n = .empty
    · rw [hs]
      simp only [ATrie.entries, List.map_nil, patricialize_nil]
      rfl
    · have hn := ih (slot cs n) (slot_mem hlen n) hs (pre ++ [n])
      rw [List.length_append, List.length_singleton] at hn
      exact ref_of_enc _ hn.1 (ref_eq_of_canonical (hc _ (slot_mem hlen n) hs))


/-! ## Main theorems -/

/-- **The node theorem.** Under any prefix `pre`, `patricialize` on the entries of a canonical
node gives a node (never `none`) whose RLP is the node's RLP and which its parent holds as the
node's reference. The equalities are on `Except`: both sides fail together, with the same error. -/
theorem patricialize_node {t : ATrie} (ht : Canonical t) (pre : List Nibble) :
    (patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length >>=
        fun r => encode (unencoded r)) = t.enc ∧
    (patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length >>=
        fun r => do let held ← encodeInternalNode keccak r; encode held) = t.ref ∧
    ∀ r, patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length = .ok r →
      r.isSome :=
  have h := patricialize_canonical ht pre
  ⟨h.1, ref_of_enc _ h.1 (ref_eq_of_canonical ht), h.2⟩

/-- **The node theorem**, when the node's RLP succeeds (any payload below `2^64` bytes). -/
theorem patricialize_node_ok {t : ATrie} (ht : Canonical t) (pre : List Nibble) {e : ByteArray}
    (he : t.enc = .ok e) :
    ∃ node, patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length =
        .ok (some node) ∧
      encode (unencoded (some node)) = t.enc ∧
      (do let held ← encodeInternalNode keccak (some node); encode held) = t.ref := by
  obtain ⟨hA, hB, hC⟩ := patricialize_node ht pre
  cases hp : patricialize keccak (t.entries.map fun e => (pre ++ e.1, e.2)) pre.length with
  | error err => rw [hp, he] at hA; cases hA
  | ok r =>
    obtain ⟨node, rfl⟩ := Option.isSome_iff_exists.mp (hC r hp)
    rw [hp] at hA hB
    exact ⟨node, rfl, hA, hB⟩

theorem entries_map_nil (t : ATrie) : (t.entries.map fun e => ([] ++ e.1, e.2)) = t.entries := by
  simp

/-- **The root theorem**, on `Except`: the RLP of `patricialize`'s root node is the root's RLP. -/
theorem patricialize_root {t : ATrie} (ht : t = .empty ∨ Canonical t) :
    (patricialize keccak t.entries 0 >>= fun r => encode (unencoded r)) = t.enc := by
  rcases ht with rfl | ht
  · rfl
  · have h := (patricialize_canonical ht []).1
    rwa [entries_map_nil, List.length_nil] at h

/-- **The root theorem**, when the root's RLP succeeds. -/
theorem patricialize_root_ok {t : ATrie} (ht : t = .empty ∨ Canonical t) {e : ByteArray}
    (he : t.enc = .ok e) :
    ∃ r, patricialize keccak t.entries 0 = .ok r ∧ encode (unencoded r) = t.enc := by
  have hA := patricialize_root ht
  cases hp : patricialize keccak t.entries 0 with
  | error err => rw [hp, he] at hA; cases hA
  | ok r => rw [hp] at hA; exact ⟨r, rfl, hA⟩

/-- The hash of the RLP of `patricialize`'s root node is `rootHash`. -/
theorem rootHash_eq {t : ATrie} (ht : t = .empty ∨ Canonical t) :
    (do let r ← patricialize keccak t.entries 0; let e ← encode (unencoded r); return keccak e) =
      t.rootHash := by
  unfold ATrie.rootHash
  rw [← patricialize_root ht]
  cases patricialize keccak t.entries 0 with
  | error _ => rfl
  | ok r => cases encode (unencoded r) <;> rfl

/-! ## Distinct keys and EthLib's `root` -/

theorem nodup_entriesFrom : ∀ (cs : List ATrie) (i : Nat), i + cs.length ≤ 16 →
    (∀ c ∈ cs, (c.entries.map Prod.fst).Nodup) → ((entriesFrom i cs).map Prod.fst).Nodup
  | [], _, _, _ => by rw [entriesFrom]; exact List.nodup_nil
  | c :: cs, i, hlen, h => by
    simp only [List.length_cons] at hlen
    rw [entriesFrom, List.map_append, List.nodup_append]
    refine ⟨?_, nodup_entriesFrom cs (i + 1) (by omega)
      (fun c hc => h c (List.mem_cons_of_mem _ hc)), ?_⟩
    · rw [List.map_map]
      have : (Prod.fst ∘ fun e : List Nibble × ByteArray => (Fin.ofNat 16 i :: e.1, e.2)) =
          (fun l => Fin.ofNat 16 i :: l) ∘ Prod.fst := rfl
      rw [this, ← List.map_map]
      exact nodup_map_of_injective (fun _ _ h => (List.cons.inj h).2) (h c List.mem_cons_self)
    · intro x hx y hy hxy
      obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hx
      obtain ⟨e, -, rfl⟩ := List.mem_map.mp hp
      obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hy
      obtain ⟨n, hn, hni⟩ := mem_entriesFrom_head cs (i + 1) (by omega) q hq
      rw [← hxy] at hn
      simp only [List.head?_cons, Option.some.injEq] at hn
      have := val_ofNat (i := i) (by omega)
      rw [hn] at this
      omega

/-- The keys of a canonical node are distinct. -/
theorem Canonical.nodup_keys {t : ATrie} (ht : Canonical t) : (t.entries.map Prod.fst).Nodup := by
  induction ht with
  | leaf => simp [ATrie.entries]
  | @ext k c _ _ _ ih =>
    rw [entries_ext, List.map_map]
    have : (Prod.fst ∘ fun e : List Nibble × ByteArray => (k ++ e.1, e.2)) =
        (fun l => k ++ l) ∘ Prod.fst := rfl
    rw [this, ← List.map_map]
    exact nodup_map_of_injective (fun _ _ h => List.append_cancel_left h) ih
  | @branch cs hlen _ _ ih =>
    rw [entries_branch]
    refine nodup_entriesFrom cs 0 (by omega) fun c hcm => ?_
    by_cases he : c = .empty
    · subst he; simp [ATrie.entries]
    · exact ih c hcm he

/-- **The bridge to EthLib's `root`.** A trie whose prepared entries are a permutation of the
entries of `t` has the root hash of `t`. -/
theorem root_eq_rootHash {trie : Trie} {obj : List (List Nibble × ByteArray)} {t : ATrie}
    (ht : t = .empty ∨ Canonical t)
    (hprep : prepareData keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    root keccak trie = t.rootHash.mapError .rlp := by
  have hnodup : (t.entries.map Prod.fst).Nodup := by
    rcases ht with rfl | ht
    · simp [ATrie.entries]
    · exact ht.nodup_keys
  have hd : Distinct obj 0 := by
    unfold Distinct
    simp only [List.drop_zero]
    exact (hperm.map Prod.fst).nodup_iff.mpr hnodup
  rw [root_of_prepareData hprep, patricialize_perm keccak hperm hd, ← rootHash_eq ht]
  cases patricialize keccak t.entries 0 with
  | error _ => rfl
  | ok r =>
    show (Except.mapError TrieError.rlp (encode (unencoded r)) >>= fun encoded =>
        pure (keccak encoded)) =
      Except.mapError TrieError.rlp (encode (unencoded r) >>= fun e => pure (keccak e))
    cases encode (unencoded r) <;> rfl

end reth_trie_sparse.abstract
