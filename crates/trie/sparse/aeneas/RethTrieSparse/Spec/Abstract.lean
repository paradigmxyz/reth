module

public import EthLib.Execution.Trie.Root
public import EthLib.Cryptography.Hash.Keccak

/-! # The abstract Merkle Patricia Trie

The arena trie of `reth-trie-sparse` is related to this tree (`Spec/WalkDefs.lean`), and this tree
to EthLib's `patricialize` and `root` (`Spec/AbstractRoot.lean`).

A branch holds its 16 child slots in order, with `empty` for an absent child. `blinded` is an
unrevealed subtree, known only by the reference its parent stores. -/

@[expose] public section

namespace reth_trie_sparse.abstract

open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

/-- Keccak-256, EthLib's implementation. -/
def keccak (b : ByteArray) : Hash32 := EthLib.Cryptography.Hash.Keccak.keccak256 b

inductive ATrie where
  | empty
  | leaf (key : List Nibble) (value : ByteArray)
  | ext (key : List Nibble) (child : ATrie)
  | branch (children : List ATrie)
  | blinded (ref : ByteArray)
  deriving Inhabited

/-- `n(·)` of the Yellow Paper, from a node's RLP: the RLP itself below 32 bytes, otherwise
`0xa0` followed by its Keccak-256. -/
def refOf (enc : ByteArray) : ByteArray :=
  if enc.size < 32 then enc else ⟨#[0xa0]⟩ ++ ⟨(keccak enc).toArray⟩

/-- An RLP list around an already encoded payload. -/
def listEnc (payload : ByteArray) : Except RlpError ByteArray := do
  return (← lengthPrefix .list payload.size) ++ payload

def leafEnc (key : List Nibble) (value : ByteArray) : Except RlpError ByteArray :=
  encode (.list [.bytes (nibbleListToCompact key true), .bytes value])

/-- An extension, around the reference of its child. -/
def extEnc (key : List Nibble) (childRef : ByteArray) : Except RlpError ByteArray := do
  let path ← encodeBytes (nibbleListToCompact key false)
  listEnc (path ++ childRef)

/-- A branch, around the concatenated references of its 16 child slots; the value is empty. -/
def branchEnc (childRefs : ByteArray) : Except RlpError ByteArray :=
  listEnc (childRefs ++ ⟨#[0x80]⟩)

mutual
/-- What a parent stores for this node: an absent child is the empty string `0x80`. -/
def ATrie.ref : ATrie → Except RlpError ByteArray
  | .empty => pure ⟨#[0x80]⟩
  | .blinded r => pure r
  | .leaf k v => refOf <$> leafEnc k v
  | .ext k c => do refOf <$> extEnc k (← c.ref)
  | .branch cs => do refOf <$> branchEnc (← refsOf cs)

/-- The concatenated references of a list of nodes. -/
def refsOf : List ATrie → Except RlpError ByteArray
  | [] => pure .empty
  | c :: cs => do return (← c.ref) ++ (← refsOf cs)
end

/-- The RLP of a revealed node, `RLP(c(·))`. A blinded node's RLP is not known. -/
def ATrie.enc : ATrie → Except RlpError ByteArray
  | .empty => pure ⟨#[0x80]⟩
  | .blinded _ => throw (.payloadTooLong 0)
  | .leaf k v => leafEnc k v
  | .ext k c => do extEnc k (← c.ref)
  | .branch cs => do branchEnc (← refsOf cs)

/-- The root hash: the hash of the root's RLP, whatever its size. -/
def ATrie.rootHash (t : ATrie) : Except RlpError Hash32 := keccak <$> t.enc

mutual
/-- The keys under a node, as paths relative to it, with their values. -/
def ATrie.entries : ATrie → List (List Nibble × ByteArray)
  | .empty => []
  | .blinded _ => []
  | .leaf k v => [(k, v)]
  | .ext k c => c.entries.map fun e => (k ++ e.1, e.2)
  | .branch cs => entriesFrom 0 cs

/-- The keys under the child slots `i, i + 1, …` of a branch. -/
def entriesFrom : Nat → List ATrie → List (List Nibble × ByteArray)
  | _, [] => []
  | i, c :: cs => (c.entries.map fun e => (Fin.ofNat 16 i :: e.1, e.2)) ++ entriesFrom (i + 1) cs
end

/-- A branch, possibly behind an extension: what an extension may point to. -/
def ATrie.isBranch : ATrie → Bool
  | .branch _ => true
  | _ => false

/-- A fully revealed node in canonical form, which is what makes the root unique: no empty values,
extensions with a nonempty key over a branch, and branches of 16 slots with at least two
children. -/
inductive Canonical : ATrie → Prop
  | leaf {k v} : v.size ≠ 0 → Canonical (.leaf k v)
  | ext {k c} : k ≠ [] → c.isBranch = true → Canonical c → Canonical (.ext k c)
  | branch {cs} : cs.length = 16 → 2 ≤ (cs.filter (· matches .leaf .. | .ext .. | .branch ..)).length →
      (∀ c ∈ cs, c ≠ .empty → Canonical c) → Canonical (.branch cs)

end reth_trie_sparse.abstract
