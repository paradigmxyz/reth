import RethTrieSparse.Spec.WalkCursor

/-! # The hashing walk, part 2: the cursor invariant -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

mutual
/-- How many nibbles the walk may append to the cursor path below a node: one per branch level
and the keys of extensions. -/
def height : ATrie → Nat
  | .ext k c => k.length + height c
  | .branch cs => 1 + heightList cs
  | _ => 0

def heightList : List ATrie → Nat
  | [] => 0
  | c :: cs => max (height c) (heightList cs)
end

theorem height_le_heightList {c : ATrie} : ∀ {cs : List ATrie}, c ∈ cs → height c ≤ heightList cs
  | _ :: _, .head _ => by simp [heightList]
  | _ :: _, .tail _ h => by simp only [heightList]; exact le_max_of_le_right (height_le_heightList h)

/-! ## Slots of a denoted branch -/

theorem slotsTree_get {f : Nat} {a : Arena} {B : BranchData} :
    ∀ {k n : Nat} {ts : List ATrie}, slotsTree f a B k n = some ts →
      ts.length = k ∧ ∀ i, i < k → slotTree f a B (n + i) = ts[i]?
  | 0, n, ts, h => by
    simp only [slotsTree, Option.some.injEq] at h; subst h; simp
  | k + 1, n, ts, h => by
    simp only [slotsTree, Option.bind_eq_bind, Option.bind_eq_some_iff, Option.pure_def, Option.some.injEq] at h
    obtain ⟨t, ht, ts', hts', rfl⟩ := h
    obtain ⟨hl, hget⟩ := slotsTree_get hts'
    refine ⟨by simp [hl], fun i hi => ?_⟩
    cases i with
    | zero => simpa using ht
    | succ i =>
      have := hget i (by omega)
      rw [show n + (i + 1) = n + 1 + i by omega, this]; simp


/-- The key of an extension node; empty for other nodes. -/
def shortKeyOf : Node → List (Fin 16)
  | .Extension k _ _ => k.nibbles
  | _ => []

theorem slot_of_dense {f : Nat} {a : Arena} {B : BranchData} {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) {d : Nat} (hd : d < (setBits (maskOf B)).length) :
    ∃ c, (childrenOf B)[d]? = some c ∧
      ts[(setBits (maskOf B))[d]]? = (if TAG ≤ c.val then (blindedView a (c.val - TAG)).map blindedTree
        else subtreeAt f a c) := by
  obtain ⟨hl, hget⟩ := slotsTree_get hts
  have hn := setBits_get_lt hd
  have hb := testBit_setBits_get hd
  have hr := rank_setBits_get hd
  have := hget _ hn
  simp only [Nat.zero_add] at this
  rw [← this]
  unfold slotTree
  rw [ite_eq_left hb, hr]
  cases hc : (childrenOf B)[d]? with
  | none =>
    exfalso
    have h2 : slotTree f a B (setBits (maskOf B))[d] = ts[(setBits (maskOf B))[d]]? := by simpa using hget _ hn
    have : (ts[(setBits (maskOf B))[d]]?).isSome := by
      rw [List.getElem?_eq_getElem (by omega)]; rfl
    rw [← h2] at this
    unfold slotTree at this; rw [ite_eq_left hb, hr, hc] at this; simp at this
  | some c => exact ⟨c, rfl, rfl⟩

theorem children_len {f : Nat} {a : Arena} {B : BranchData} {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) : (setBits (maskOf B)).length ≤ (childrenOf B).length := by
  rcases Nat.eq_zero_or_pos (setBits (maskOf B)).length with h | h
  · omega
  · obtain ⟨c, hc, -⟩ := slot_of_dense hts (d := (setBits (maskOf B)).length - 1) (by omega)
    have := (List.getElem?_eq_some_iff.mp hc).1
    omega


theorem denotes_branchlike {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie} {nod : Node}
    {j : arena.node_arena.Index} (ht : subtreeAt (f + 1) a i = some t) (hn : nodesView a i.val = some nod)
    (hj : branchIdxOf nod i = some j) :
    ∃ B ts, nodesView a j.val = some (.Branch B) ∧ slotsTree f a B 16 0 = some ts ∧
      height t = (shortKeyOf nod).length + 1 + heightList ts := by
  unfold subtreeAt at ht
  rw [hn] at ht
  cases nod with
  | Branch B =>
    simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    simp only [branchTree, Option.map_eq_some_iff] at ht
    obtain ⟨ts, hts, rfl⟩ := ht
    exact ⟨B, ts, hn, hts, by simp [height, shortKeyOf]⟩
  | Extension k c st =>
    cases c with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j' =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      dsimp only at ht
      cases hb : nodesView a j'.val with
      | none => rw [hb] at ht; simp at ht
      | some nb =>
        rw [hb] at ht
        cases nb with
        | Branch B =>
          simp only [branchTree, Option.map_map, Option.map_eq_some_iff] at ht
          obtain ⟨ts, hts, rfl⟩ := ht
          exact ⟨B, ts, rfl, hts, by simp [height, shortKeyOf]; omega⟩
        | _ => simp at ht
  | _ => simp [branchIdxOf] at hj

theorem denotes_child {f : Nat} {a : Arena} {B : BranchData} {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) {d : Nat} (hd : d < (setBits (maskOf B)).length)
    {c : arena.node_arena.BranchChild} (hc : (childrenOf B)[d]? = some c) (hcb : c.val < TAG) :
    ∃ tc, subtreeAt f a c = some tc ∧ height tc ≤ heightList ts := by
  obtain ⟨c', hc', hslot⟩ := slot_of_dense hts hd
  rw [hc] at hc'; cases hc'
  rw [ite_eq_right (by omega)] at hslot
  have hn := setBits_get_lt hd
  obtain ⟨hl, -⟩ := slotsTree_get hts
  rw [List.getElem?_eq_getElem (by omega)] at hslot
  exact ⟨_, hslot.symm, height_le_heightList (List.getElem_mem _)⟩


/-! ## The invariant -/

/-- A stack entry: a branch or extension denoting a trie whose nibbles fit after its path. -/
def Entered (a : Arena) (e : Entry) : Prop :=
  ∃ f t nod, subtreeAt (f + 1) a e.index = some t ∧ nodesView a e.index.val = some nod ∧
    (nod matches .Branch _ | .Extension ..) ∧ e.path_len.val + height t ≤ 64

/-- Every child at a dense position below `d` needs no visit. -/
def DoneBelow (a : Arena) (B : BranchData) (d : Nat) : Prop := ∀ d' < d, ¬ DescendAt a B d'

/-- `e'` is the child of `e` being visited, at dense position `e.next - 1`. -/
def Link (a : Arena) (e e' : Entry) : Prop :=
  ∃ nod j B, nodesView a e.index.val = some nod ∧ descendable nod = true ∧ branchIdxOf nod e.index = some j ∧
    nodesView a j.val = some (.Branch B) ∧ 1 ≤ e.next_dense_idx.val ∧
    (childrenOf B)[e.next_dense_idx.val - 1]? = some e'.index ∧ e'.index.val < TAG ∧
    DoneBelow a B (e.next_dense_idx.val - 1) ∧
    e'.path_len.val = e.path_len.val + (shortKeyOf nod).length + 1

def Chain (a : Arena) : List Entry → Prop
  | e :: e' :: rest => Link a e e' ∧ Chain a (e' :: rest)
  | _ => True

/-- The head while it is still scanning its children. -/
def Scanning (a : Arena) (e : Entry) : Prop :=
  ∃ nod, nodesView a e.index.val = some nod ∧ descendable nod = true ∧
    ∀ j B, branchIdxOf nod e.index = some j → nodesView a j.val = some (.Branch B) →
      DoneBelow a B e.next_dense_idx.val

/-- A node is cached. -/
def IsCached (a : Arena) (i : arena.node_arena.Index) : Prop :=
  ∃ nod r ep, nodesView a i.val = some nod ∧ stateOf nod = some (.Cached r ep)

/-- The part of the cursor invariant about the stack, for the walk from `root` at path length `base`. -/
structure Core (a : Arena) (root : arena.node_arena.Index) (base : Nat) (c : Cursor) : Prop where
  entered : ∀ e ∈ c.stack.val, Entered a e
  path : ∀ e ∈ c.stack.val, e.path_len.val ≤ c.path.nibbles.length
  chain : Chain a c.stack.val
  bottom : ∀ e, c.stack.val.head? = some e → e.index = root ∧ e.path_len.val = base

/-- The cursor invariant: a finished head waits to be popped, otherwise it is scanning. -/
def Inv (a : Arena) (root : arena.node_arena.Index) (base : Nat) (c : Cursor) : Prop :=
  Core a root base c ∧
    ∀ e, c.stack.val.getLast? = some e → if c.needs_pop then IsCached a e.index else Scanning a e

theorem chain_cons {a : Arena} {e : Entry} {es : List Entry} (h : Chain a (e :: es)) : Chain a es := by
  cases es with
  | nil => trivial
  | cons e' rest => exact h.2

theorem chain_append_last {a : Arena} :
    ∀ {es : List Entry} {e h' : Entry}, Chain a (es ++ [e]) → h'.index = e.index → h'.path_len = e.path_len →
      Chain a (es ++ [h'])
  | [], _, _, _, _, _ => trivial
  | [x], e, h', hc, hi, hp => by
    obtain ⟨⟨nod, j, B, h1, h2, h3, h4, h5, h6, h7, h8, h9⟩, -⟩ := hc
    exact ⟨⟨nod, j, B, h1, h2, h3, h4, h5, by rw [hi]; exact h6, by rw [hi]; exact h7, h8, by rw [hp]; exact h9⟩, trivial⟩
  | x :: y :: rest, e, h', hc, hi, hp => by
    exact ⟨hc.1, chain_append_last (es := y :: rest) hc.2 hi hp⟩

theorem chain_prefix {a : Arena} : ∀ {l₁ l₂ : List Entry}, Chain a (l₁ ++ l₂) → Chain a l₁
  | [], _, _ => trivial
  | [_], _, _ => trivial
  | _ :: y :: rest, _, h => ⟨h.1, chain_prefix (l₁ := y :: rest) h.2⟩

/-- Path lengths increase along the chain. -/
theorem chain_path_lt {a : Arena} :
    ∀ {es : List Entry} {e : Entry}, Chain a (es ++ [e]) → ∀ x ∈ es, x.path_len.val < e.path_len.val
  | [], _, _, x, hx => by simp at hx
  | [y], e, hc, x, hx => by
    simp at hx; subst hx
    obtain ⟨⟨nod, j, B, -, -, -, -, -, -, -, -, h9⟩, -⟩ := hc
    omega
  | y :: z :: rest, e, hc, x, hx => by
    have ih := chain_path_lt (es := z :: rest) hc.2
    obtain ⟨nod, j, B, -, -, -, -, -, -, -, -, h9⟩ := hc.1
    rcases List.mem_cons.mp hx with rfl | hx
    · have := ih z (by simp); omega
    · exact ih x hx

theorem chain_length {a : Arena} {es : List Entry} {e : Entry} (hc : Chain a (es ++ [e])) :
    es.length ≤ e.path_len.val := by
  have hlt := chain_path_lt hc
  -- the path lengths of `es` are distinct naturals below `e.path_len`
  have hsorted : ∀ (l : List Entry) (e : Entry), Chain a (l ++ [e]) → l.length ≤ e.path_len.val := by
    intro l
    induction l using List.reverseRecOn with
    | nil => intro e _; simp
    | append_singleton l x ih =>
      intro e hc'
      have h1 : Chain a (l ++ [x]) := chain_prefix (l₂ := [e]) (by simpa using hc')
      have h2 := ih x h1
      have h3 := chain_path_lt hc' x (by simp)
      simp; omega
  exact hsorted es e hc

end reth_trie_sparse.spec
