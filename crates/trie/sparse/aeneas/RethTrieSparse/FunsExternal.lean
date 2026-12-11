-- Models of the external functions `reth-trie-sparse` calls (hand-written, trusted).
-- Functions defined here are definitions, not axioms; the axioms left are never called by
-- the verified functions (`#print axioms` in Proofs/Axioms.lean checks this).
module
public import Aeneas
public import RethTrieSparse.Types
public import RethTrieSparse.Model
@[expose] public section
open Aeneas Aeneas.Std Result ControlFlow Error
set_option linter.dupNamespace false
set_option linter.hashCommand false
set_option linter.unusedVariables false
set_option linter.style.whitespace false
set_option linter.style.setOption false
set_option linter.style.longLine false
set_option linter.internalConstructors false

open reth_trie_sparse

/-! ## `core` and `alloc` -/

@[rust_fun "core::mem::take"]
def core.mem.take {T : Type _} (defaultDefaultInst : core.default.Default T) (dest : T) :
    Result (T × T) := do
  let d ← defaultDefaultInst.default
  ok (dest, d)

@[rust_fun "core::option::{core::ops::try_trait::Try<core::option::Option<@T>, @T, core::option::Option<!>>}::branch"]
def core.option.Option.Insts.CoreOpsTry_traitTry.branch {T : Type _} :
    Option T → Result (core.ops.control_flow.ControlFlow (Option Never) T)
  | none => ok (.Break none)
  | some x => ok (.Continue x)

@[rust_fun "core::option::{core::ops::try_trait::FromResidual<core::option::Option<@T>, core::option::Option<!>>}::from_residual"]
def core.option.Option.Insts.CoreOpsTry_traitFromResidualOptionNever.from_residual
    (T : Type _) (_ : Option Never) : Result (Option T) := ok none

/-- Capacity is not modelled: it only decides when memory is released. -/
@[rust_fun "alloc::vec::{alloc::vec::Vec<@T>}::capacity"]
axiom alloc.vec.Vec.capacity {T : Type _} (A : Type _) : alloc.vec.Vec T → Result Std.Usize

@[rust_fun "alloc::vec::{alloc::vec::Vec<@T>}::shrink_to_fit"]
def alloc.vec.Vec.shrink_to_fit {T : Type _} (A : Type _) (v : alloc.vec.Vec T) :
    Result (alloc.vec.Vec T) := ok v

@[rust_fun "alloc::vec::{alloc::vec::Vec<@T>}::shrink_to"]
def alloc.vec.Vec.shrink_to {T : Type _} (A : Type _) (v : alloc.vec.Vec T) (_ : Std.Usize) :
    Result (alloc.vec.Vec T) := ok v

@[rust_fun "alloc::vec::{alloc::vec::Vec<@T>}::pop"]
def alloc.vec.Vec.pop {T : Type _} (A : Type _) (v : alloc.vec.Vec T) :
    Result ((Option T) × (alloc.vec.Vec T)) :=
  match h : v.val.getLast? with
  | none => ok (none, v)
  | some x => ok (some x, alloc.vec.Vec.from v.val.dropLast (by
      have := v.property; simp only [List.length_dropLast]; omega))

@[rust_fun "alloc::vec::{alloc::vec::Vec<@T>}::clear"]
def alloc.vec.Vec.clear {T : Type _} (A : Type _) (_ : alloc.vec.Vec T) :
    Result (alloc.vec.Vec T) := ok (alloc.vec.Vec.new T)

@[rust_fun "alloc::vec::{core::default::Default<alloc::vec::Vec<@T>>}::default"]
def alloc.vec.Vec.Insts.CoreDefaultDefault.default (T : Type _) : Result (alloc.vec.Vec T) :=
  ok (alloc.vec.Vec.new T)

/-! ## alloy-trie -/

@[rust_fun "alloy_trie::nodes::extension::{alloy_trie::nodes::extension::ExtensionNodeRef<'a>}::new"]
def alloy_trie.nodes.extension.ExtensionNodeRef.new (key : nybbles.nibbles.Nibbles)
    (child : Slice Std.U8) : Result alloy_trie.nodes.extension.ExtensionNodeRef :=
  ok { key, child }

/-- `<T as Encodable>::rlp`: append the node's encoding to `buf`, then reference the whole
buffer with `RlpNode::from_rlp`. -/
def alloy_trie.rlpInto (enc : Option (List Std.U8)) (buf : alloc.vec.Vec Std.U8) :
    Result (alloy_trie.nodes.rlp.RlpNode × (alloc.vec.Vec Std.U8)) :=
  match enc with
  | none => fail panic
  | some enc =>
    let out := buf.val ++ enc
    if h : out.length ≤ Usize.max then ok (model.rlpNodeFromRlp out, alloc.vec.Vec.from out h)
    else fail maximumSizeExceeded

@[rust_fun "alloy_trie::nodes::extension::{alloy_trie::nodes::extension::ExtensionNodeRef<'a>}::rlp"]
def alloy_trie.nodes.extension.ExtensionNodeRef.rlp
    (self : alloy_trie.nodes.extension.ExtensionNodeRef) (buf : alloc.vec.Vec Std.U8) :
    Result (alloy_trie.nodes.rlp.RlpNode × (alloc.vec.Vec Std.U8)) :=
  alloy_trie.rlpInto (model.extensionEncoding self.key self.child.val) buf

@[rust_fun "alloy_trie::nodes::leaf::{alloy_trie::nodes::leaf::LeafNodeRef<'a>}::rlp"]
def alloy_trie.nodes.leaf.LeafNodeRef.rlp
    (self : alloy_trie.nodes.leaf.LeafNodeRef) (buf : alloc.vec.Vec Std.U8) :
    Result (alloy_trie.nodes.rlp.RlpNode × (alloc.vec.Vec Std.U8)) :=
  alloy_trie.rlpInto (model.leafEncoding self.key self.value.val) buf

@[rust_fun "alloy_trie::nodes::rlp::{core::clone::Clone<alloy_trie::nodes::rlp::RlpNode>}::clone"]
def alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone
    (r : alloy_trie.nodes.rlp.RlpNode) : Result alloy_trie.nodes.rlp.RlpNode := ok r

@[rust_fun "alloy_trie::nodes::rlp::{core::default::Default<alloy_trie::nodes::rlp::RlpNode>}::default"]
def alloy_trie.nodes.rlp.RlpNode.Insts.CoreDefaultDefault.default :
    Result alloy_trie.nodes.rlp.RlpNode := ok ⟨[], by simp⟩

@[rust_fun "alloy_trie::nodes::rlp::{core::ops::deref::Deref<alloy_trie::nodes::rlp::RlpNode, [u8]>}::deref"]
def alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref
    (r : alloy_trie.nodes.rlp.RlpNode) : Result (Slice Std.U8) :=
  ok (Slice.from r.bytes (by have := r.length_le; scalar_tac))

/-! ## `reth-trie-sparse` items outside the model

Derived `Clone` impls of `Copy` types are the identity. The rest are never called by the
verified functions. -/

@[rust_fun "reth_trie_sparse::arena::node_arena::{core::clone::Clone<reth_trie_sparse::arena::node_arena::Index>}::clone"]
def arena.node_arena.Index.Insts.CoreCloneClone.clone (i : arena.node_arena.Index) :
    Result arena.node_arena.Index := ok i

@[rust_fun "reth_trie_sparse::arena::node_arena::{core::clone::Clone<reth_trie_sparse::arena::node_arena::BranchChild>}::clone"]
def arena.node_arena.BranchChild.Insts.CoreCloneClone.clone (c : arena.node_arena.BranchChild) :
    Result arena.node_arena.BranchChild := ok c

/-- [core::hash::impls::{impl core::hash::Hash for u32}::hash]:
    Source: '/rustc/library/core/src/hash/mod.rs', lines 813:16-813:56; this code is generated from a macro invocation at: '/rustc/library/core/src/hash/mod.rs', lines 831:4-844:5
    Name pattern: [core::hash::impls::{core::hash::Hash<u32>}::hash]
    Visibility: public -/
@[rust_fun "core::hash::impls::{core::hash::Hash<u32>}::hash"]
axiom U32.Insts.CoreHashHash.hash
  {H : Type _} (HasherInst : core.hash.Hasher H) : Std.U32 → H → Result H

/-- [reth_trie_sparse::arena::node_arena::{impl core::fmt::Debug for reth_trie_sparse::arena::node_arena::NodeArena}::fmt]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 18:9-18:14
    Visibility: public -/
axiom arena.node_arena.NodeArena.Insts.CoreFmtDebug.fmt
  :
  arena.node_arena.NodeArena → core.fmt.Formatter → Result
    ((core.result.Result Unit core.fmt.Error) × core.fmt.Formatter)

/-- [reth_trie_sparse::arena::node_arena::{impl core::clone::Clone for reth_trie_sparse::arena::node_arena::NodeArena}::clone]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 18:16-18:21
    Visibility: public -/
axiom arena.node_arena.NodeArena.Insts.CoreCloneClone.clone
  : arena.node_arena.NodeArena → Result arena.node_arena.NodeArena

/-- [reth_trie_sparse::arena::node_arena::{reth_trie_sparse::arena::node_arena::NodeArena}::adopt_blinded]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 156:4-161:5 -/
axiom arena.node_arena.NodeArena.adopt_blinded
  :
  arena.node_arena.NodeArena → arena.node_arena.NodeArena → Result
    (arena.node_arena.BlindedMarks × arena.node_arena.NodeArena ×
    arena.node_arena.NodeArena)

/-- [reth_trie_sparse::arena::node_arena::{reth_trie_sparse::arena::node_arena::NodeArena}::sweep_blinded]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 166:4-232:5 -/
axiom arena.node_arena.NodeArena.sweep_blinded
  :
  arena.node_arena.NodeArena → arena.node_arena.BlindedMarks → Result
    arena.node_arena.NodeArena

/-- [reth_trie_sparse::arena::node_arena::{impl core::fmt::Debug for reth_trie_sparse::arena::node_arena::Index}::fmt]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 256:9-256:14
    Visibility: public -/
axiom arena.node_arena.Index.Insts.CoreFmtDebug.fmt
  :
  arena.node_arena.Index → core.fmt.Formatter → Result ((core.result.Result
    Unit core.fmt.Error) × core.fmt.Formatter)

/-- [reth_trie_sparse::arena::node_arena::{reth_trie_sparse::arena::node_arena::BlindedMarks}::mark]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 290:4-297:5 -/
axiom arena.node_arena.BlindedMarks.mark
  :
  arena.node_arena.BlindedMarks → arena.node_arena.BranchChild → Result
    arena.node_arena.BlindedMarks

/-- [reth_trie_sparse::arena::node_arena::{impl core::fmt::Debug for reth_trie_sparse::arena::node_arena::BranchChild}::fmt]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 357:4-362:5
    Visibility: public -/
axiom arena.node_arena.BranchChild.Insts.CoreFmtDebug.fmt
  :
  arena.node_arena.BranchChild → core.fmt.Formatter → Result
    ((core.result.Result Unit core.fmt.Error) × core.fmt.Formatter)
