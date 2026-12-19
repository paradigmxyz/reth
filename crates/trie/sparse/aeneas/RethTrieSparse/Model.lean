-- Models of what alloy-trie computes, in terms of EthLib's MPT and RLP specification.
-- Hand-written and trusted: see README.md.
module
public import Aeneas
public import EthLib.Execution.Trie.Root
public import EthLib.Cryptography.Hash.Keccak
public import RethTrieSparse.TypesExternal
public import RethTrieSparse.Spec.Abstract
@[expose] public section
open Aeneas Aeneas.Std Result ControlFlow Error
set_option linter.dupNamespace false
set_option linter.hashCommand false
set_option linter.unusedVariables false
set_option linter.style.whitespace false
set_option linter.style.setOption false
set_option linter.style.longLine false
set_option linter.internalConstructors false

namespace reth_trie_sparse.model

open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

/-- A Rust byte sequence as an EthLib byte string. -/
def toBytes (l : List Std.U8) : ByteArray := ⟨(l.map fun b => UInt8.ofBitVec b.bv).toArray⟩

/-- An EthLib byte string as a Rust byte sequence. -/
def ofBytes (b : ByteArray) : List Std.U8 := b.data.toList.map fun x => ⟨x.toBitVec⟩

/-- Keccak-256, EthLib's implementation. -/
def keccak (b : ByteArray) : Hash32 := abstract.keccak b

theorem ofBytes_length (b : ByteArray) : (ofBytes b).length = b.size := by
  unfold ofBytes ByteArray.size; simp

/-- `RlpNode::from_rlp`: an encoding shorter than 32 bytes is kept as is, a longer one is
replaced by `0xa0` followed by its Keccak-256 hash. -/
def rlpNodeFromRlp (enc : List Std.U8) : alloy_trie.nodes.rlp.RlpNode :=
  if h : enc.length < 32 then ⟨enc, by omega⟩
  else ⟨160#u8 :: ofBytes ⟨(keccak (toBytes enc)).toArray⟩, by simp [ofBytes_length, ByteArray.size]⟩

/-- What `LeafNodeRef::encode` writes: the RLP list of the hex-prefix encoded key (leaf flag
set) and the value as a byte string. `none` where EthLib has no encoding (a payload of
`2^64` bytes or more). -/
def leafEncoding (key : nybbles.nibbles.Nibbles) (value : List Std.U8) : Option (List Std.U8) :=
  match encode (.list [.bytes (nibbleListToCompact key.nibbles true), .bytes (toBytes value)]) with
  | .ok b => some (ofBytes b)
  | .error _ => none

/-- What `ExtensionNodeRef::encode` writes: an RLP list of the hex-prefix encoded key (leaf
flag clear), followed by the child reference copied verbatim (it is already RLP). -/
def extensionEncoding (key : nybbles.nibbles.Nibbles) (child : List Std.U8) :
    Option (List Std.U8) :=
  let enc : Except RlpError ByteArray := do
    let path ← encodeBytes (nibbleListToCompact key.nibbles false)
    let payload := path ++ toBytes child
    return (← lengthPrefix .list payload.size) ++ payload
  match enc with
  | .ok b => some (ofBytes b)
  | .error _ => none


/-- What `BranchNodeRef::encode` writes for the 16 given child slot references (each a child's
reference, or `0x80` for no child), with an empty value. -/
def branchEncoding (slots : List (List Std.U8)) : Option (List Std.U8) :=
  match abstract.branchEnc (toBytes slots.flatten) with
  | .ok b => some (ofBytes b)
  | .error _ => none

end reth_trie_sparse.model
