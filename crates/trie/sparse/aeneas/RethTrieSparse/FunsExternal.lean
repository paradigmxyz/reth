-- Models of the external functions `reth-trie-sparse` calls (hand-written, trusted).
-- Functions defined here are definitions, not axioms. The axioms left are never called by the
-- verified functions, or only on paths that panic or format messages (`Axioms.lean` checks this).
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

@[rust_fun "core::option::{core::option::Option<@T>}::as_mut"]
def core.option.Option.as_mut {T : Type _} (o : Option T) : Result ((Option T) × (Option T → Option T)) :=
  ok (o, fun o' => o')

@[rust_fun "core::option::{core::option::Option<@T>}::unwrap_or_else"]
def core.option.Option.unwrap_or_else {T : Type _} {F : Type _}
    (opsfunctionFnOnceFTupleTInst : core.ops.function.FnOnce F Unit T) (o : Option T) (f : F) :
    Result T :=
  match o with
  | some x => ok x
  | none => opsfunctionFnOnceFTupleTInst.call_once f ()

@[rust_fun "core::option::{core::option::Option<@T>}::unwrap_or_default"]
def core.option.Option.unwrap_or_default {T : Type _} (defaultDefaultInst : core.default.Default T)
    (o : Option T) : Result T :=
  match o with
  | some x => ok x
  | none => defaultDefaultInst.default

@[rust_fun "core::option::{core::option::Option<@T>}::filter"]
def core.option.Option.filter {T : Type _} {P : Type _}
    (opsfunctionFnOncePTupleSharedTBoolInst : core.ops.function.FnOnce P T Bool) (o : Option T) (p : P) :
    Result (Option T) :=
  match o with
  | none => ok none
  | some x => do
    let b ← opsfunctionFnOncePTupleSharedTBoolInst.call_once p x
    ok (if b then some x else none)

@[rust_fun "core::option::{core::option::Option<&'0 @T>}::copied"]
def core.option.OptionShared0T.copied {T : Type _} (markerCopyInst : core.marker.Copy T) (o : Option T) :
    Result (Option T) := ok o

@[rust_fun "core::slice::{[@T]}::last"]
def core.slice.Slice.last {T : Type _} (s : Slice T) : Result (Option T) := ok s.val.getLast?

@[rust_fun "core::slice::{[@T]}::last_mut"]
def core.slice.Slice.last_mut {T : Type _} (s : Slice T) : Result ((Option T) × (Option T → Slice T)) :=
  ok (s.val.getLast?, fun o => match o with
    | none => s
    | some y => Slice.from (s.val.set (s.val.length - 1) y) (by have := s.property; simpa using this))

@[rust_fun "core::convert::{core::convert::AsRef<&'0 @T, @U>}::as_ref"]
def Shared0T.Insts.CoreConvertAsRef.as_ref {T : Type _} {U : Type _} (AsRefInst : core.convert.AsRef T U)
    (x : T) : Result U :=
  AsRefInst.as_ref x

@[rust_fun "core::convert::{core::convert::AsRef<[@T], [@T]>}::as_ref"]
def Slice.Insts.CoreConvertAsRefSlice.as_ref {T : Type _} (s : Slice T) : Result (Slice T) := ok s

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

/-! ## Trie updates (not modelled) -/

@[rust_fun "std::collections::hash::map::{std::collections::hash::map::HashMap<@K, @V, @S, @A>}::insert"]
def std.collections.hash.map.HashMap.insert {K : Type _} {V : Type _} {S : Type _} {A : Type _}
    {Clause2_Hasher : Type _} (corecmpEqInst : core.cmp.Eq K) (corehashHashInst : core.hash.Hash K)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher)
    (m : std.collections.hash.map.HashMap K V S A) (k : K) (v : V) :
    Result ((Option V) × (std.collections.hash.map.HashMap K V S A)) := ok (none, m)

@[rust_fun "std::collections::hash::map::{std::collections::hash::map::HashMap<@K, @V, @S, @A>}::remove"]
def std.collections.hash.map.HashMap.remove {K : Type _} {V : Type _} {S : Type _} {A : Type _} {Q : Type _}
    {Clause2_Hasher : Type _} (corecmpEqInst : core.cmp.Eq K) (corehashHashInst : core.hash.Hash K)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher) (coreborrowBorrowInst : core.borrow.Borrow K Q)
    (corehashHashInst1 : core.hash.Hash Q) (corecmpEqInst1 : core.cmp.Eq Q)
    (m : std.collections.hash.map.HashMap K V S A) (k : Q) :
    Result ((Option V) × (std.collections.hash.map.HashMap K V S A)) := ok (none, m)

@[rust_fun "std::collections::hash::set::{std::collections::hash::set::HashSet<@T, @S, @A>}::insert"]
def std.collections.hash.set.HashSet.insert {T : Type _} {S : Type _} {A : Type _} {Clause2_Hasher : Type _}
    (corecmpEqInst : core.cmp.Eq T) (corehashHashInst : core.hash.Hash T)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher)
    (m : std.collections.hash.set.HashSet T S A) (x : T) :
    Result (Bool × (std.collections.hash.set.HashSet T S A)) := ok (true, m)

@[rust_fun "std::collections::hash::set::{std::collections::hash::set::HashSet<@T, @S, @A>}::remove"]
def std.collections.hash.set.HashSet.remove {T : Type _} {S : Type _} {A : Type _} {Q : Type _}
    {Clause2_Hasher : Type _} (corecmpEqInst : core.cmp.Eq T) (corehashHashInst : core.hash.Hash T)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher) (coreborrowBorrowInst : core.borrow.Borrow T Q)
    (corehashHashInst1 : core.hash.Hash Q) (corecmpEqInst1 : core.cmp.Eq Q)
    (m : std.collections.hash.set.HashSet T S A) (x : Q) :
    Result (Bool × (std.collections.hash.set.HashSet T S A)) := ok (false, m)

/-! Merging the trie updates of a subtrie into its parent's (only reached when collecting
updates): the collections are not modelled, so their iterators are empty. -/

@[rust_fun "std::collections::hash::map::{std::collections::hash::map::HashMap<@K, @V, @S, @A>}::keys"]
def std.collections.hash.map.HashMap.keys {K : Type _} {V : Type _} {S : Type _} {A : Type _}
    (m : std.collections.hash.map.HashMap K V S A) : Result (std.collections.hash.map.Keys K V) :=
  ok ()

@[rust_fun "std::collections::hash::map::{std::collections::hash::map::HashMap<@K, @V, @S, @A>}::drain"]
def std.collections.hash.map.HashMap.drain {K : Type _} {V : Type _} {S : Type _} {A : Type _}
    (m : std.collections.hash.map.HashMap K V S A) :
    Result ((std.collections.hash.map.Drain K V A) × (std.collections.hash.map.HashMap K V S A)) :=
  ok ((), m)

@[rust_fun "std::collections::hash::map::{core::iter::traits::iterator::Iterator<std::collections::hash::map::Keys<'a, @K, @V>, &'a @K>}::next"]
def std.collections.hash.map.Keys.Insts.CoreIterTraitsIteratorIteratorSharedAK.next {K : Type _} {V : Type _}
    (it : std.collections.hash.map.Keys K V) : Result ((Option K) × (std.collections.hash.map.Keys K V)) :=
  ok (none, it)

@[rust_fun "std::collections::hash::map::{core::iter::traits::iterator::Iterator<std::collections::hash::map::Drain<'a, @K, @V, @A>, (@K, @V)>}::size_hint"]
def std.collections.hash.map.Drain.Insts.CoreIterTraitsIteratorIteratorPair.size_hint {K : Type _} {V : Type _}
    {A : Type _} (it : std.collections.hash.map.Drain K V A) : Result (Std.Usize × (Option Std.Usize)) :=
  ok (0#usize, some 0#usize)

@[rust_fun "std::collections::hash::map::{core::iter::traits::iterator::Iterator<std::collections::hash::map::Drain<'a, @K, @V, @A>, (@K, @V)>}::next"]
def std.collections.hash.map.Drain.Insts.CoreIterTraitsIteratorIteratorPair.next {K : Type _} {V : Type _}
    {A : Type _} (it : std.collections.hash.map.Drain K V A) :
    Result ((Option (K × V)) × (std.collections.hash.map.Drain K V A)) :=
  ok (none, it)

@[rust_fun "std::collections::hash::map::{core::iter::traits::collect::Extend<std::collections::hash::map::HashMap<@K, @V, @S, @A>, (@K, @V)>}::extend"]
def std.collections.hash.map.HashMap.Insts.CoreIterTraitsCollectExtendPair.extend {K : Type _} {V : Type _}
    {S : Type _} {A : Type _} {I : Type _} {Clause2_Hasher : Type _} {Clause3_IntoIter : Type _}
    (corecmpEqInst : core.cmp.Eq K) (corehashHashInst : core.hash.Hash K)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher)
    (intoIterInst : core.iter.traits.collect.IntoIterator I (K × V) Clause3_IntoIter)
    (m : std.collections.hash.map.HashMap K V S A) (i : I) : Result (std.collections.hash.map.HashMap K V S A) :=
  ok m

@[rust_fun "std::collections::hash::set::{std::collections::hash::set::HashSet<@T, @S, @A>}::drain"]
def std.collections.hash.set.HashSet.drain {T : Type _} {S : Type _} {A : Type _}
    (m : std.collections.hash.set.HashSet T S A) :
    Result ((std.collections.hash.set.Drain T A) × (std.collections.hash.set.HashSet T S A)) :=
  ok ((), m)

@[rust_fun "std::collections::hash::set::{core::iter::traits::collect::Extend<std::collections::hash::set::HashSet<@T, @S, @A>, @T>}::extend"]
def std.collections.hash.set.HashSet.Insts.CoreIterTraitsCollectExtend.extend {T : Type _} {S : Type _}
    {A : Type _} {I : Type _} {Clause2_Hasher : Type _} {Clause3_IntoIter : Type _}
    (corecmpEqInst : core.cmp.Eq T) (corehashHashInst : core.hash.Hash T)
    (corehashBuildHasherInst : core.hash.BuildHasher S Clause2_Hasher)
    (intoIterInst : core.iter.traits.collect.IntoIterator I T Clause3_IntoIter)
    (m : std.collections.hash.set.HashSet T S A) (i : I) : Result (std.collections.hash.set.HashSet T S A) :=
  ok m

@[rust_fun "std::collections::hash::set::{core::iter::traits::collect::IntoIterator<&'a std::collections::hash::set::HashSet<@T, @S, @A>, &'a @T, std::collections::hash::set::Iter<'a, @T>>}::into_iter"]
def SharedAHashSet.Insts.CoreIterTraitsCollectIntoIteratorSharedATIter.into_iter {T : Type _} {S : Type _}
    {A : Type _} (m : std.collections.hash.set.HashSet T S A) : Result (std.collections.hash.set.Iter T) :=
  ok ()

@[rust_fun "std::collections::hash::set::{core::iter::traits::iterator::Iterator<std::collections::hash::set::Iter<'a, @K>, &'a @K>}::next"]
def std.collections.hash.set.Iter.Insts.CoreIterTraitsIteratorIteratorSharedAK.next {K : Type _}
    (it : std.collections.hash.set.Iter K) : Result ((Option K) × (std.collections.hash.set.Iter K)) :=
  ok (none, it)

@[rust_fun "std::collections::hash::set::{core::iter::traits::iterator::Iterator<std::collections::hash::set::Drain<'a, @K, @A>, @K>}::size_hint"]
def std.collections.hash.set.Drain.Insts.CoreIterTraitsIteratorIterator.size_hint {K : Type _} {A : Type _}
    (it : std.collections.hash.set.Drain K A) : Result (Std.Usize × (Option Std.Usize)) :=
  ok (0#usize, some 0#usize)

@[rust_fun "std::collections::hash::set::{core::iter::traits::iterator::Iterator<std::collections::hash::set::Drain<'a, @K, @A>, @K>}::next"]
def std.collections.hash.set.Drain.Insts.CoreIterTraitsIteratorIterator.next {K : Type _} {A : Type _}
    (it : std.collections.hash.set.Drain K A) : Result ((Option K) × (std.collections.hash.set.Drain K A)) :=
  ok (none, it)


/-! ## `TrieMask` and `BranchNodeMasks` -/

/-- The number of set bits among the low 16. -/
def popcount16 (x : Nat) : Nat := ((List.range 16).filter x.testBit).length

theorem popcount16_le (x : Nat) : popcount16 x ≤ 16 := by
  unfold popcount16; exact (List.length_filter_le _ _).trans (by simp)

def u16OfNat (n : Nat) (h : n < 2 ^ 16) : Std.U16 := ⟨BitVec.ofNat 16 n⟩

def u8OfNat (n : Nat) (h : n < 2 ^ 8) : Std.U8 := ⟨BitVec.ofNat 8 n⟩

@[rust_fun "alloy_trie::mask::{alloy_trie::mask::TrieMask}::is_bit_set"]
def alloy_trie.mask.TrieMask.is_bit_set (m : alloy_trie.mask.TrieMask) (i : Std.U8) : Result Bool :=
  if i.val < 16 then ok (m.bits.val.testBit i.val) else fail integerOverflow

@[rust_fun "alloy_trie::mask::{alloy_trie::mask::TrieMask}::count_bits"]
def alloy_trie.mask.TrieMask.count_bits (m : alloy_trie.mask.TrieMask) : Result Std.U8 :=
  ok (u8OfNat (popcount16 m.bits.val) (by have := popcount16_le m.bits.val; omega))

@[rust_fun "alloy_trie::mask::{alloy_trie::mask::TrieMask}::iter"]
def alloy_trie.mask.TrieMask.iter (m : alloy_trie.mask.TrieMask) : Result alloy_trie.mask.TrieMaskIter :=
  ok ⟨m.bits⟩

/-- The lowest set bit of a nonzero `u16`. -/
def lowestBit (x : Nat) : Nat := ((List.range 16).find? x.testBit).getD 0

theorem lowestBit_lt (x : Nat) : lowestBit x < 16 := by
  unfold lowestBit
  cases h : (List.range 16).find? x.testBit with
  | none => simp
  | some i => simpa using List.mem_range.mp (List.mem_of_find?_eq_some h)

@[rust_fun "alloy_trie::mask::{core::iter::traits::iterator::Iterator<alloy_trie::mask::TrieMaskIter, u8>}::next"]
def alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next (it : alloy_trie.mask.TrieMaskIter) :
    Result ((Option Std.U8) × alloy_trie.mask.TrieMaskIter) :=
  if it.mask.val = 0 then ok (none, it)
  else ok (some (u8OfNat (lowestBit it.mask.val) (by have := lowestBit_lt it.mask.val; omega)),
    ⟨u16OfNat (it.mask.val &&& (it.mask.val - 1))
      (lt_of_le_of_lt Nat.and_le_left (by have := it.mask.hBounds; simpa [U16.numBits] using this))⟩)

@[rust_fun "alloy_trie::mask::{core::iter::traits::iterator::Iterator<alloy_trie::mask::TrieMaskIter, u8>}::size_hint"]
def alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.size_hint (it : alloy_trie.mask.TrieMaskIter) :
    Result (Std.Usize × (Option Std.Usize)) :=
  let n : Std.Usize := ⟨BitVec.ofNat _ (popcount16 it.mask.val)⟩
  ok (n, some n)

def zeroMask : alloy_trie.mask.TrieMask := ⟨⟨0⟩⟩

@[rust_fun "reth_trie_common::trie::{core::default::Default<reth_trie_common::trie::BranchNodeMasks>}::default"]
def reth_trie_common.trie.BranchNodeMasks.Insts.CoreDefaultDefault.default :
    Result reth_trie_common.trie.BranchNodeMasks := ok ⟨zeroMask, zeroMask⟩

@[rust_fun "reth_trie_common::trie::{reth_trie_common::trie::BranchNodeMasks}::is_empty"]
def reth_trie_common.trie.BranchNodeMasks.is_empty (m : reth_trie_common.trie.BranchNodeMasks) : Result Bool :=
  ok (m.hash_mask.bits.val = 0 && m.tree_mask.bits.val = 0)

/-- Sets bit `nibble` of a mask when `b`. -/
def setBitIf (m : alloy_trie.mask.TrieMask) (nibble : Nat) (h : nibble < 16) (b : Bool) : alloy_trie.mask.TrieMask :=
  if b then ⟨u16OfNat (m.bits.val ||| 2 ^ nibble) (Nat.or_lt_two_pow
    (by have := m.bits.hBounds; simpa [U16.numBits] using this) (Nat.pow_lt_pow_right (by omega) h))⟩
  else m

@[rust_fun "reth_trie_common::trie::{reth_trie_common::trie::BranchNodeMasks}::set_child_bits"]
def reth_trie_common.trie.BranchNodeMasks.set_child_bits (m : reth_trie_common.trie.BranchNodeMasks)
    (nibble : Std.U8) (hash_bit tree_bit : Bool) : Result reth_trie_common.trie.BranchNodeMasks :=
  if h : nibble.val < 16 then
    ok ⟨setBitIf m.hash_mask nibble.val h hash_bit, setBitIf m.tree_mask nibble.val h tree_bit⟩
  else fail integerOverflow

/-! ## `Nibbles` -/

@[rust_fun "nybbles::nibbles::{core::default::Default<nybbles::nibbles::Nibbles>}::default"]
def nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault.default : Result nybbles.nibbles.Nibbles :=
  ok ⟨[], by simp⟩

@[rust_fun "nybbles::nibbles::{core::clone::Clone<nybbles::nibbles::Nibbles>}::clone"]
def nybbles.nibbles.Nibbles.Insts.CoreCloneClone.clone (n : nybbles.nibbles.Nibbles) :
    Result nybbles.nibbles.Nibbles := ok n

@[rust_fun "nybbles::nibbles::{core::cmp::PartialEq<nybbles::nibbles::Nibbles, nybbles::nibbles::Nibbles>}::eq"]
def nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles.eq (a b : nybbles.nibbles.Nibbles) : Result Bool :=
  ok (a.nibbles == b.nibbles)

@[rust_fun "nybbles::nibbles::{core::cmp::Eq<nybbles::nibbles::Nibbles>}::assert_fields_are_eq"]
def nybbles.nibbles.Nibbles.Insts.CoreCmpEq.assert_fields_are_eq (_ : nybbles.nibbles.Nibbles) : Result Unit :=
  ok ()

@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::len"]
def nybbles.nibbles.Nibbles.len (n : nybbles.nibbles.Nibbles) : Result Std.Usize :=
  ok ⟨BitVec.ofNat _ n.nibbles.length⟩

@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::is_empty"]
def nybbles.nibbles.Nibbles.is_empty (n : nybbles.nibbles.Nibbles) : Result Bool :=
  ok (n.nibbles.isEmpty)

/-- `slice_unchecked(start, end)`: nibbles `start..end`. Out of range is a bug (only checked in
debug builds); the model fails. -/
@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::slice_unchecked"]
def nybbles.nibbles.Nibbles.slice_unchecked (n : nybbles.nibbles.Nibbles) (start stop : Std.Usize) :
    Result nybbles.nibbles.Nibbles :=
  if start.val ≤ stop.val ∧ stop.val ≤ n.nibbles.length then
    ok ⟨(n.nibbles.take stop.val).drop start.val, by have := n.length_le; simp; omega⟩
  else fail undef

/-- `push_unchecked(nibble)`: appends the low four bits. Past 64 nibbles is undefined behaviour;
the model fails. -/
@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::push_unchecked"]
def nybbles.nibbles.Nibbles.push_unchecked (n : nybbles.nibbles.Nibbles) (nibble : Std.U8) :
    Result nybbles.nibbles.Nibbles :=
  if h : n.nibbles.length < 64 then
    ok ⟨n.nibbles ++ [Fin.ofNat 16 nibble.val], by simp; omega⟩
  else fail undef

@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::extend"]
def nybbles.nibbles.Nibbles.extend (n other : nybbles.nibbles.Nibbles) : Result nybbles.nibbles.Nibbles :=
  if h : n.nibbles.length + other.nibbles.length ≤ 64 then
    ok ⟨n.nibbles ++ other.nibbles, by simp; omega⟩
  else fail panic

@[rust_fun "nybbles::nibbles::{nybbles::nibbles::Nibbles}::truncate"]
def nybbles.nibbles.Nibbles.truncate (n : nybbles.nibbles.Nibbles) (new_len : Std.Usize) :
    Result nybbles.nibbles.Nibbles :=
  if new_len.val ≤ n.nibbles.length then
    ok ⟨n.nibbles.take new_len.val, by have := n.length_le; simp; omega⟩
  else fail panic

/-! ## `SmallVec` -/

@[rust_fun "smallvec::{smallvec::SmallVec<@A, @Clause0_Item>}::as_slice"]
def smallvec.SmallVec.as_slice {A : Type _} {Clause0_Item : Type _} (ArrayInst : smallvec.Array A Clause0_Item)
    (v : smallvec.SmallVec A Clause0_Item) : Result (Slice Clause0_Item) := ok v.items

@[rust_fun "smallvec::{smallvec::Array<[@T; @N], @T>}::size"]
def Array.Insts.SmallvecArray.size (T : Type _) (N : Std.Usize) : Result Std.Usize := ok N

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

@[rust_fun "alloy_trie::nodes::branch::{alloy_trie::nodes::branch::BranchNodeRef<'a>}::new"]
def alloy_trie.nodes.branch.BranchNodeRef.new (stack : Slice alloy_trie.nodes.rlp.RlpNode)
    (state_mask : alloy_trie.mask.TrieMask) : Result alloy_trie.nodes.branch.BranchNodeRef :=
  ok { stack, state_mask }

/-- The 16 child slots of a branch, from slot `i` on: the next child reference where the mask has
a bit, otherwise the empty string `0x80`. -/
def model.branchSlots (mask : Nat) : Nat → Nat → List (List Std.U8) → List (List Std.U8)
  | 0, _, _ => []
  | n + 1, i, cs =>
    if mask.testBit i then cs.headD [] :: model.branchSlots mask n (i + 1) cs.tail
    else [128#u8] :: model.branchSlots mask n (i + 1) cs

/-- `BranchNodeRef::rlp`: the children are the last `popcount(state_mask)` entries of the stack
(it panics when there are fewer); the branch value is empty. -/
@[rust_fun "alloy_trie::nodes::branch::{alloy_trie::nodes::branch::BranchNodeRef<'a>}::rlp"]
def alloy_trie.nodes.branch.BranchNodeRef.rlp
    (self : alloy_trie.nodes.branch.BranchNodeRef) (buf : alloc.vec.Vec Std.U8) :
    Result (alloy_trie.nodes.rlp.RlpNode × (alloc.vec.Vec Std.U8)) :=
  let n := self.stack.val.length
  let k := popcount16 self.state_mask.bits.val
  if k ≤ n then
    alloy_trie.rlpInto (model.branchEncoding
      (model.branchSlots self.state_mask.bits.val 16 0 ((self.stack.val.drop (n - k)).map (·.bytes)))) buf
  else fail panic

@[rust_fun "alloy_trie::nodes::branch::{alloy_trie::nodes::branch::BranchNodeCompact}::new"]
def alloy_trie.nodes.branch.BranchNodeCompact.new {T0 : Type _} {T1 : Type _} {T2 : Type _}
    (i0 : core.convert.Into T0 alloy_trie.mask.TrieMask) (i1 : core.convert.Into T1 alloy_trie.mask.TrieMask)
    (i2 : core.convert.Into T2 alloy_trie.mask.TrieMask) (state_mask : T0) (tree_mask : T1) (hash_mask : T2)
    (hashes : alloc.vec.Vec (alloy_primitives.bits.fixed.FixedBytes 32#usize))
    (root_hash : Option (alloy_primitives.bits.fixed.FixedBytes 32#usize)) :
    Result alloy_trie.nodes.branch.BranchNodeCompact := do
  let s ← i0.into state_mask
  let t ← i1.into tree_mask
  let h ← i2.into hash_mask
  ok { state_mask := s, tree_mask := t, hash_mask := h, hashes, root_hash }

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

@[rust_fun "alloy_trie::nodes::rlp::{alloy_trie::nodes::rlp::RlpNode}::as_slice"]
def alloy_trie.nodes.rlp.RlpNode.as_slice (r : alloy_trie.nodes.rlp.RlpNode) : Result (Slice Std.U8) :=
  ok (Slice.from r.bytes (by have := r.length_le; scalar_tac))

@[rust_fun "alloy_trie::nodes::rlp::{alloy_trie::nodes::rlp::RlpNode}::is_hash"]
def alloy_trie.nodes.rlp.RlpNode.is_hash (r : alloy_trie.nodes.rlp.RlpNode) : Result Bool :=
  ok (r.bytes.length = 33)

@[rust_fun "alloy_trie::nodes::rlp::{alloy_trie::nodes::rlp::RlpNode}::word_rlp"]
def alloy_trie.nodes.rlp.RlpNode.word_rlp (w : alloy_primitives.bits.fixed.FixedBytes 32#usize) :
    Result alloy_trie.nodes.rlp.RlpNode :=
  ok ⟨160#u8 :: w.val, by have := w.property; simp at this ⊢⟩

@[rust_fun "alloy_trie::nodes::rlp::{alloy_trie::nodes::rlp::RlpNode}::as_hash"]
def alloy_trie.nodes.rlp.RlpNode.as_hash (r : alloy_trie.nodes.rlp.RlpNode) :
    Result (Option (alloy_primitives.bits.fixed.FixedBytes 32#usize)) :=
  if h : r.bytes.length = 33 then ok (some (Array.make 32#usize r.bytes.tail (by simp [h])))
  else ok none

/-- Keccak-256, EthLib's implementation. -/
def model.keccakFixed (l : List Std.U8) : alloy_primitives.bits.fixed.FixedBytes 32#usize :=
  Array.make 32#usize (model.ofBytes ⟨(model.keccak (model.toBytes l)).toArray⟩)
    (by simp [model.ofBytes_length, ByteArray.size])

@[rust_fun "alloy_primitives::utils::keccak256"]
def alloy_primitives.utils.keccak256 {T : Type _} (inst : core.convert.AsRef T (Slice Std.U8)) (x : T) :
    Result (alloy_primitives.bits.fixed.FixedBytes 32#usize) := do
  let s ← inst.as_ref x
  ok (model.keccakFixed s.val)

/-- The root of the empty trie: the hash of the empty string's RLP `0x80`. -/
@[rust_fun "alloy_trie::EMPTY_ROOT_HASH"]
def alloy_trie.EMPTY_ROOT_HASH : Result (alloy_primitives.bits.fixed.FixedBytes 32#usize) :=
  ok (model.keccakFixed [128#u8])

/-! ## `reth-trie-sparse` items outside the model

Derived `Clone` impls of `Copy` types are the identity. The rest are never called by the
verified functions, or only on paths that panic. -/

@[rust_fun "reth_trie_sparse::arena::node_arena::{core::clone::Clone<reth_trie_sparse::arena::node_arena::Index>}::clone"]
def arena.node_arena.Index.Insts.CoreCloneClone.clone (i : arena.node_arena.Index) :
    Result arena.node_arena.Index := ok i

@[rust_fun "reth_trie_sparse::arena::node_arena::{core::clone::Clone<reth_trie_sparse::arena::node_arena::BranchChild>}::clone"]
def arena.node_arena.BranchChild.Insts.CoreCloneClone.clone (c : arena.node_arena.BranchChild) :
    Result arena.node_arena.BranchChild := ok c

/-- [core::fmt::{impl core::fmt::Debug for &'_0 mut T}::fmt]:
    Source: '/rustc/library/core/src/fmt/mod.rs', lines 2877:12-2877:58; this code is generated from a macro invocation at: '/rustc/library/core/src/fmt/mod.rs', lines 2883:0-2883:83
    Name pattern: [core::fmt::{core::fmt::Debug<&'0 mut @T>}::fmt]
    Visibility: public -/
@[rust_fun "core::fmt::{core::fmt::Debug<&'0 mut @T>}::fmt"]
axiom Mut0T.Insts.CoreFmtDebug.fmt
  {T : Type _} (DebugInst : core.fmt.Debug T) :
  T → core.fmt.Formatter → Result ((core.result.Result Unit core.fmt.Error)
    × core.fmt.Formatter)

/-- [core::fmt::{impl core::fmt::Display for bool}::fmt]:
    Source: '/rustc/library/core/src/fmt/mod.rs', lines 2911:4-2911:50
    Name pattern: [core::fmt::{core::fmt::Display<bool>}::fmt]
    Visibility: public -/
@[rust_fun "core::fmt::{core::fmt::Display<bool>}::fmt"]
axiom Bool.Insts.CoreFmtDisplay.fmt
  :
  Bool → core.fmt.Formatter → Result ((core.result.Result Unit
    core.fmt.Error) × core.fmt.Formatter)

/-- [core::hash::impls::{impl core::hash::Hash for u32}::hash]:
    Source: '/rustc/library/core/src/hash/mod.rs', lines 813:16-813:56; this code is generated from a macro invocation at: '/rustc/library/core/src/hash/mod.rs', lines 831:4-844:5
    Name pattern: [core::hash::impls::{core::hash::Hash<u32>}::hash]
    Visibility: public -/
@[rust_fun "core::hash::impls::{core::hash::Hash<u32>}::hash"]
axiom U32.Insts.CoreHashHash.hash
  {H : Type _} (HasherInst : core.hash.Hasher H) : Std.U32 → H → Result H

/-- [core::iter::adapters::enumerate::{impl core::iter::traits::iterator::Iterator<(usize, Clause0_Item)> for core::iter::adapters::enumerate::Enumerate<I>}::size_hint]:
    Source: '/rustc/library/core/src/iter/adapters/enumerate.rs', lines 87:4-87:49
    Name pattern: [core::iter::adapters::enumerate::{core::iter::traits::iterator::Iterator<core::iter::adapters::enumerate::Enumerate<@I>, (usize, @Clause0_Item)>}::size_hint]
    Visibility: public -/
@[rust_fun
  "core::iter::adapters::enumerate::{core::iter::traits::iterator::Iterator<core::iter::adapters::enumerate::Enumerate<@I>, (usize, @Clause0_Item)>}::size_hint"]
axiom
  core.iter.adapters.enumerate.Enumerate.Insts.CoreIterTraitsIteratorIteratorPairUsizeClause0_Item.size_hint
  {I : Type _} {Clause0_Item : Type _} (traitsiteratorIteratorInst :
  core.iter.traits.iterator.Iterator I Clause0_Item) :
  core.iter.adapters.enumerate.Enumerate I → Result (Std.Usize × (Option
    Std.Usize))

/-- [core::iter::traits::iterator::Iterator::size_hint]:
    Source: '/rustc/library/core/src/iter/traits/iterator.rs', lines 189:4-189:49
    Name pattern: [core::iter::traits::iterator::Iterator::size_hint]
    Visibility: public -/
@[trait_default, rust_fun "core::iter::traits::iterator::Iterator::size_hint"]
axiom core.iter.traits.iterator.Iterator.size_hint.default
  {Self : Type _} {Clause0_Item : Type _} (IteratorInst :
  core.iter.traits.iterator.Iterator Self Clause0_Item) :
  Self → Result (Std.Usize × (Option Std.Usize))

/-- [alloy_primitives::map::hasher::{impl core::hash::Hasher for alloy_primitives::map::hasher::DefaultHasher}::finish]:
    Source: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/alloy-primitives-1.7.3/src/map/hasher.rs', lines 122:4-122:27
    Name pattern: [alloy_primitives::map::hasher::{core::hash::Hasher<alloy_primitives::map::hasher::DefaultHasher>}::finish]
    Visibility: public -/
@[rust_fun
  "alloy_primitives::map::hasher::{core::hash::Hasher<alloy_primitives::map::hasher::DefaultHasher>}::finish"]
axiom alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish
  : alloy_primitives.map.hasher.DefaultHasher → Result Std.U64

/-- [alloy_primitives::map::hasher::{impl core::hash::Hasher for alloy_primitives::map::hasher::DefaultHasher}::write]:
    Source: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/alloy-primitives-1.7.3/src/map/hasher.rs', lines 91:8-91:38; this code is generated from a macro invocation at: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/alloy-primitives-1.7.3/src/map/hasher.rs', lines 98:4-112:5
    Name pattern: [alloy_primitives::map::hasher::{core::hash::Hasher<alloy_primitives::map::hasher::DefaultHasher>}::write]
    Visibility: public -/
@[rust_fun
  "alloy_primitives::map::hasher::{core::hash::Hasher<alloy_primitives::map::hasher::DefaultHasher>}::write"]
axiom alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write
  :
  alloy_primitives.map.hasher.DefaultHasher → Slice Std.U8 → Result
    alloy_primitives.map.hasher.DefaultHasher

/-- [alloy_primitives::map::hasher::{impl core::hash::BuildHasher<alloy_primitives::map::hasher::DefaultHasher> for alloy_primitives::map::hasher::DefaultHashBuilder}::build_hasher]:
    Source: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/alloy-primitives-1.7.3/src/map/hasher.rs', lines 65:4-65:42
    Name pattern: [alloy_primitives::map::hasher::{core::hash::BuildHasher<alloy_primitives::map::hasher::DefaultHashBuilder, alloy_primitives::map::hasher::DefaultHasher>}::build_hasher]
    Visibility: public -/
@[rust_fun
  "alloy_primitives::map::hasher::{core::hash::BuildHasher<alloy_primitives::map::hasher::DefaultHashBuilder, alloy_primitives::map::hasher::DefaultHasher>}::build_hasher"]
axiom
  alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher
  :
  alloy_primitives.map.hasher.DefaultHashBuilder → Result
    alloy_primitives.map.hasher.DefaultHasher

/-- [nybbles::nibbles::{impl core::fmt::Debug for nybbles::nibbles::Nibbles}::fmt]:
    Source: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/nybbles-0.4.8/src/nibbles.rs', lines 100:4-100:60
    Name pattern: [nybbles::nibbles::{core::fmt::Debug<nybbles::nibbles::Nibbles>}::fmt]
    Visibility: public -/
@[rust_fun
  "nybbles::nibbles::{core::fmt::Debug<nybbles::nibbles::Nibbles>}::fmt"]
axiom nybbles.nibbles.Nibbles.Insts.CoreFmtDebug.fmt
  :
  nybbles.nibbles.Nibbles → core.fmt.Formatter → Result
    ((core.result.Result Unit core.fmt.Error) × core.fmt.Formatter)

/-- [nybbles::nibbles::{impl core::hash::Hash for nybbles::nibbles::Nibbles}::hash]:
    Source: '/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/nybbles-0.4.8/src/nibbles.rs', lines 127:4-127:56
    Name pattern: [nybbles::nibbles::{core::hash::Hash<nybbles::nibbles::Nibbles>}::hash]
    Visibility: public -/
@[rust_fun
  "nybbles::nibbles::{core::hash::Hash<nybbles::nibbles::Nibbles>}::hash"]
axiom nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash
  {H : Type _} (corehashHasherInst : core.hash.Hasher H) :
  nybbles.nibbles.Nibbles → H → Result H

/-- [reth_trie_sparse::arena::nodes::{impl core::fmt::Debug for reth_trie_sparse::arena::nodes::ArenaSparseNode}::fmt]:
    Source: 'crates/trie/sparse/src/arena/nodes.rs', lines 144:9-144:14
    Visibility: public -/
axiom arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt
  :
  arena.nodes.ArenaSparseNode → core.fmt.Formatter → Result
    ((core.result.Result Unit core.fmt.Error) × core.fmt.Formatter)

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
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 158:4-163:5 -/
axiom arena.node_arena.NodeArena.adopt_blinded
  :
  arena.node_arena.NodeArena → arena.node_arena.NodeArena → Result
    (arena.node_arena.BlindedMarks × arena.node_arena.NodeArena ×
    arena.node_arena.NodeArena)

/-- [reth_trie_sparse::arena::node_arena::{reth_trie_sparse::arena::node_arena::NodeArena}::sweep_blinded]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 168:4-234:5 -/
axiom arena.node_arena.NodeArena.sweep_blinded
  :
  arena.node_arena.NodeArena → arena.node_arena.BlindedMarks → Result
    arena.node_arena.NodeArena

/-- [reth_trie_sparse::arena::node_arena::{impl core::fmt::Debug for reth_trie_sparse::arena::node_arena::Index}::fmt]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 258:9-258:14
    Visibility: public -/
axiom arena.node_arena.Index.Insts.CoreFmtDebug.fmt
  :
  arena.node_arena.Index → core.fmt.Formatter → Result ((core.result.Result
    Unit core.fmt.Error) × core.fmt.Formatter)

/-- [reth_trie_sparse::arena::node_arena::{reth_trie_sparse::arena::node_arena::BlindedMarks}::mark]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 292:4-299:5 -/
axiom arena.node_arena.BlindedMarks.mark
  :
  arena.node_arena.BlindedMarks → arena.node_arena.BranchChild → Result
    arena.node_arena.BlindedMarks

/-- [reth_trie_sparse::arena::node_arena::{impl core::fmt::Debug for reth_trie_sparse::arena::node_arena::BranchChild}::fmt]:
    Source: 'crates/trie/sparse/src/arena/node_arena.rs', lines 359:4-364:5
    Visibility: public -/
axiom arena.node_arena.BranchChild.Insts.CoreFmtDebug.fmt
  :
  arena.node_arena.BranchChild → core.fmt.Formatter → Result
    ((core.result.Result Unit core.fmt.Error) × core.fmt.Formatter)


/-- [reth_trie_sparse::arena::{reth_trie_sparse::arena::ArenaParallelSparseTrie}::hash_subtries_in_parallel]:
rayon's parallel map. Left opaque (a definition with a hidden body, not an axiom): the theorem
about `root` takes as a hypothesis that it hashes the subtries as the serial loop does. -/
opaque arena.ArenaParallelSparseTrie.hash_subtries_in_parallel :
    alloc.vec.Vec (arena.node_arena.Index × arena.ArenaSparseSubtrie) → traits.TrieNodeEpoch →
      Result (alloc.vec.Vec (arena.node_arena.Index × arena.ArenaSparseSubtrie)) :=
  fun _ _ => fail .panic
