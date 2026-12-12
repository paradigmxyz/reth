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

/-! Types the verified code only passes around stay opaque. -/

@[rust_type "alloy_primitives::map::hasher::DefaultHashBuilder"]
axiom alloy_primitives.map.hasher.DefaultHashBuilder : Type

@[rust_type "alloy_primitives::map::hasher::DefaultHasher"]
axiom alloy_primitives.map.hasher.DefaultHasher : Type


/-! The collections of trie updates are not modelled: no specification here is about them. -/

@[rust_type "std::collections::hash::map::HashMap"]
def std.collections.hash.map.HashMap (K : Type _) (V : Type _) (S : Type _) (A : Type _) : Type := Unit

@[rust_type "std::collections::hash::set::HashSet"]
def std.collections.hash.set.HashSet (T : Type _) (S : Type _) (A : Type _) : Type := Unit

/-- Iterators over the collections of trie updates: empty, like the collections. -/
@[rust_type "std::collections::hash::map::Keys"]
def std.collections.hash.map.Keys (K : Type _) (V : Type _) : Type := Unit

@[rust_type "std::collections::hash::map::Drain"]
def std.collections.hash.map.Drain (K : Type _) (V : Type _) (A : Type _) : Type := Unit

@[rust_type "std::collections::hash::set::Drain"]
def std.collections.hash.set.Drain (K : Type _) (A : Type _) : Type := Unit

@[rust_type "std::collections::hash::set::Iter"]
def std.collections.hash.set.Iter (K : Type _) : Type := Unit


/-- `Arc<T>` is its contents: nothing here depends on sharing. -/
@[rust_type "alloc::rcs::arc::Arc", reducible]
def alloc.rcs.arc.Arc (T : Type _) : Type _ := T

/-- `ProofV2TargetParent`: the known parent branch depth (strictly below 64), or no parent. -/
@[rust_type "reth_trie_common::target_v2::ProofV2TargetParent"]
structure reth_trie_common.target_v2.ProofV2TargetParent where
  len : Option (Fin 64)

/-! Types whose contents the specifications talk about. -/

/-- `alloy_trie::TrieMask`: a `u16`, bit `i` for nibble `i`. -/
@[rust_type "alloy_trie::mask::TrieMask"]
structure alloy_trie.mask.TrieMask where
  bits : Std.U16

/-- `alloy_trie::TrieMaskIter`: the bits not yet yielded. -/
@[rust_type "alloy_trie::mask::TrieMaskIter"]
structure alloy_trie.mask.TrieMaskIter where
  mask : Std.U16

/-- `smallvec::SmallVec`: its elements. -/
@[rust_type "smallvec::SmallVec"]
structure smallvec.SmallVec (A : Type _) (Clause0_Item : Type _) where
  items : Slice Clause0_Item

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

/-- `smallvec::IntoIter`: the elements not yet yielded. -/
@[rust_type "smallvec::IntoIter"]
structure smallvec.IntoIter (A : Type _) (Clause0_Item : Type _) where
  items : List Clause0_Item

/-- Only the Ok constructor of the reveal result occurs in this slice. -/
@[rust_type "reth_execution_errors::trie::SparseTrieError"]
def reth_execution_errors.trie.SparseTrieError := Unit

/-- The no-op tracing stub's span guard carries no data. -/
@[reducible, rust_type "tracing::Entered"]
def tracing.Entered := Unit
