-- Models of the external types `reth-trie-sparse` uses (hand-written, trusted).
module
public import Aeneas
@[expose] public section
open Aeneas Aeneas.Std Result ControlFlow Error
set_option linter.dupNamespace false
set_option linter.hashCommand false
set_option linter.unusedVariables false
set_option linter.style.whitespace false
set_option linter.style.setOption false
set_option linter.style.longLine false
set_option linter.internalConstructors false

/-! Types that the verified code only passes around stay opaque. -/

@[rust_type "alloy_trie::mask::TrieMask"]
axiom alloy_trie.mask.TrieMask : Type

@[rust_type "smallvec::SmallVec"]
axiom smallvec.SmallVec (A : Type _) (Clause0_Item : Type _) : Type

/-- Subtries are outside the model of `NodeArena`. -/
@[rust_type "reth_trie_sparse::arena::ArenaSparseSubtrie"]
axiom arena.ArenaSparseSubtrie : Type

/-! Types whose contents the specifications talk about. -/

/-- `nybbles::Nibbles`: a path of at most 64 nibbles.

The Rust type packs the nibbles into a `U256`; the model is the sequence it denotes. -/
@[rust_type "nybbles::nibbles::Nibbles"]
structure nybbles.nibbles.Nibbles where
  nibbles : List (Fin 16)
  length_le : nibbles.length ≤ 64

instance : Inhabited nybbles.nibbles.Nibbles := ⟨⟨[], by simp⟩⟩

/-- `alloy_trie::RlpNode`: how a parent references a trie node, at most 33 bytes.

Either the node's RLP encoding, when shorter than 32 bytes, or `0xa0` followed by its
Keccak-256 hash. The Rust type is an `ArrayVec<u8, 33>`; the model is its bytes. -/
@[rust_type "alloy_trie::nodes::rlp::RlpNode"]
structure alloy_trie.nodes.rlp.RlpNode where
  bytes : List Std.U8
  length_le : bytes.length ≤ 33

instance : Inhabited alloy_trie.nodes.rlp.RlpNode := ⟨⟨[], by simp⟩⟩
