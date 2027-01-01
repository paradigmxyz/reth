import RethTrieSparse.Spec.Encoding

/-! # Definitions for the hashing walk (`update_cached_rlp`)

* `subtreeAt f a i`: the abstract trie (`abstract.ATrie`) that node `i` of arena `a` denotes,
  following revealed children, blinded children (by their stored reference) and subtries, with
  `f` levels of fuel. It ignores node states and branch masks.
* `SameShape a a'`: `a'` differs from `a` only in node states and branch masks.
* `CacheOK a`: every cached node caches exactly the reference of what it denotes.
-/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

abbrev State := arena.nodes.ArenaSparseNodeState
abbrev BranchData := arena.nodes.ArenaSparseNodeBranch

/-- The set nibbles of a mask, in increasing order: the order of a branch's dense children. -/
def setBits (mask : Nat) : List Nat := (List.range 16).filter mask.testBit

/-- The dense position of nibble `n` among a branch's children. -/
def rank (mask : Nat) (n : Nat) : Nat := ((List.range n).filter mask.testBit).length

def maskOf (b : BranchData) : Nat := b.state_mask.bits.val

def childrenOf (b : BranchData) : List arena.node_arena.BranchChild := b.children.items.val

/-- An unrevealed child, as a trie known by the reference stored for it. -/
def blindedTree (r : RlpNode) : ATrie := .blinded (model.toBytes r.bytes)

mutual
/-- What node `i` denotes, with `f` levels of fuel. -/
def subtreeAt : Nat → Arena → arena.node_arena.Index → Option ATrie
  | 0, _, _ => none
  | f + 1, a, i =>
    match nodesView a i.val with
    | some (.EmptyRoot _) => some .empty
    | some (.Leaf _ v k) => some (.leaf k.nibbles (model.toBytes v.val))
    | some (.Extension k (.Blinded r) _) => some (.ext k.nibbles (blindedTree r))
    | some (.Extension k (.Revealed j) _) =>
      match nodesView a j.val with
      | some (.Branch b) => (branchTree f a b).map (.ext k.nibbles)
      | _ => none
    | some (.Branch b) => branchTree f a b
    | some (.Subtrie s) => subtreeAt f s.arena s.root
    | _ => none

/-- The 16 child slots of a branch. -/
def branchTree : Nat → Arena → BranchData → Option ATrie
  | f, a, b => (slotsTree f a b 16 0).map .branch

/-- Child slots `n, n + 1, …` (`k` of them) of a branch. -/
def slotsTree : Nat → Arena → BranchData → Nat → Nat → Option (List ATrie)
  | _, _, _, 0, _ => some []
  | f, a, b, k + 1, n => do
    let t ← slotTree f a b n
    let ts ← slotsTree f a b k (n + 1)
    pure (t :: ts)

/-- Child slot `n` of a branch. -/
def slotTree : Nat → Arena → BranchData → Nat → Option ATrie
  | f, a, b, n =>
    if (maskOf b).testBit n then
      match (childrenOf b)[rank (maskOf b) n]? with
      | some c =>
        if TAG ≤ c.val then (blindedView a (c.val - TAG)).map blindedTree
        else subtreeAt f a c
      | none => none
    else some .empty
end

/-- Node `i` denotes `t`. -/
def Denotes (a : Arena) (i : arena.node_arena.Index) (t : ATrie) : Prop := ∃ f, subtreeAt f a i = some t

/-! ## Shapes -/

/-- A node without its state and branch masks. -/
def erase : Node → Node
  | .EmptyRoot _ => .EmptyRoot .Revealed
  | .Branch b => .Branch { b with state := .Revealed, branch_masks := ⟨zeroMask, zeroMask⟩ }
  | .Extension k c _ => .Extension k c .Revealed
  | .Leaf _ v k => .Leaf .Revealed v k
  | n => n

/-- `a'` differs from `a` only in node states and branch masks. -/
def SameShape (a a' : Arena) : Prop :=
  a'.nodes.val.map erase = a.nodes.val.map erase ∧ a'.free = a.free ∧ a'.blinded = a.blinded ∧
    a'.blinded_free = a.blinded_free

/-! ## Cached references -/

/-- The state a node keeps for itself (`ArenaSparseNode::state_ref`). -/
def stateOf : Node → Option State
  | .EmptyRoot s => some s
  | .Branch b => some b.state
  | .Extension _ _ s => some s
  | .Leaf s _ _ => some s
  | _ => none

/-- The reference cached for a node denoting `t`: the empty root caches the empty root hash,
every other node the reference its parent stores. -/
def cachedRef (t : ATrie) : Option (List U8) :=
  match t with
  | .empty => some (160#u8 :: (model.keccakFixed [128#u8]).val)
  | t => match t.ref with
    | .ok b => some (model.ofBytes b)
    | .error _ => none

/-- Every cached node of `a` caches the reference of what it denotes. -/
def CacheOK (a : Arena) : Prop :=
  ∀ f i t n r ep, subtreeAt f a i = some t → nodesView a i.val = some n → stateOf n = some (.Cached r ep) →
    cachedRef t = some r.bytes

end reth_trie_sparse.spec
