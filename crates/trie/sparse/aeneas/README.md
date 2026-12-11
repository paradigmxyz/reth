# Aeneas proofs for `reth-trie-sparse`

A Lean model of part of `reth-trie-sparse`, generated from the Rust code by
[Charon](https://github.com/AeneasVerif/charon) and [Aeneas](https://github.com/AeneasVerif/aeneas),
and proofs about it. Node encodings are checked against [EthLib](https://github.com/ethereum/EthLib)'s
Lean specification of RLP and the Merkle Patricia Trie (Yellow Paper appendices B–D).

## What is proved

`RethTrieSparse/Spec/NodeArena.lean` specifies `NodeArena` by two partial maps, occupied slot ↦ node
(`nodesView`) and live blinded slot ↦ RLP (`blindedView`), and an invariant `Wf`. For every operation:
it does not panic under its stated precondition, keeps `Wf`, and changes the maps exactly as stated.

- `new`, `with_capacity`, `default`: empty maps.
- `insert` (reusing a free slot or pushing), `remove`, `drain_node`, `get`, `contains_key`,
  `arena[idx]`, `arena[idx] = …`, `len`.
- `insert_blinded`, `blinded`, `take_blinded`.
- `Index::new` and the `BranchChild` tag-bit packing: `revealed`, `blinded`, `is_blinded`,
  `revealed_index`, `blinded_slot`.
- `len` counts the occupied slots exactly while every free slot is on the free list (`Tight`), which
  `insert`, `remove` and `arena[idx] = …` keep. `drain_node` gives that up on purpose.

`RethTrieSparse/Spec/Encoding.lean`:

- `encode_leaf`: an uncached leaf is cached with exactly `n(leaf)`, EthLib's node reference (its RLP
  when shorter than 32 bytes, otherwise `0xa0` and its Keccak-256), and that reference is pushed onto
  `rlp_node_buf`. The epoch is `new_epoch` for a dirty leaf and `UNMODIFIED` otherwise. A cached leaf
  only pushes its cached reference. No other node changes.
- `encode_blinded_extension`: the same for an extension whose branch is blinded, for any item whose
  encoding is the stored child reference.
- `RlpNode::from_rlp` agrees with EthLib's `n(·)` (`rlpNodeFromRlp_eq`).

`RethTrieSparse/Axioms.lean` fails the build if any of these theorems uses `sorry` or an axiom
beyond Lean's standard three and three opaque types.

Planted bugs in the Rust code are rejected, including: `insert` not writing a reused slot, `remove`
not freeing the slot, `take_blinded` not freeing the side-table slot, `blinded_slot` keeping the tag
bit, a wrong epoch in either encoder, and `encode_leaf` without `rlp_buf.clear()`.

## What is trusted

- **Charon and Aeneas**: that the generated `Types.lean` and `Funs.lean` mean what the Rust code does.
- **The hand-written models** (`TypesExternal.lean`, `FunsExternal.lean`, `Model.lean`) of the code
  the extraction does not cover. They are definitions, not axioms:
  - `Nibbles` is a list of at most 64 nibbles; `RlpNode` is at most 33 bytes.
  - `LeafNodeRef::rlp` and `ExtensionNodeRef::rlp` append EthLib's encoding of the node, then reference
    the buffer with `RlpNode::from_rlp`: the bytes themselves below 32 bytes, otherwise `0xa0` and the
    Keccak-256 (EthLib's implementation) of them.
  - `Vec::pop`, `clear`, `shrink_to`/`shrink_to_fit` (identity: capacity is not modelled), `mem::take`,
    `Option`'s `?`, and the `Clone` impls of `Copy` types.
- **EthLib's definitions** (`encode`, `unencoded`, `encodeInternalNode`, `nibbleListToCompact`).
- **Lean's kernel**.

## Not covered

- `NodeArena::iter`, `iter_mut`, `adopt_blinded`, `sweep_blinded` and `BlindedMarks::mark`: Aeneas
  cannot translate the iterator adapters (closures over nested borrows), so they are left out.
- Branch encoding, `update_cached_rlp`, updates and the rest of `ArenaParallelSparseTrie`.
- Callers outside the model are not checked against the preconditions here.

## Running

```bash
# Lean, at the version in lean-toolchain
curl https://elan.lean-lang.org/elan-init.sh -sSf | sh
lake exe cache get
lake build
```

To regenerate the model after changing the Rust code, put `charon` (built from the commit in
`charon-pin`) and `aeneas` (release `nightly-2026.12.11-0a8562f`) on `PATH` and run `./extract.sh`.
Never edit `Types.lean`, `Funs.lean` or the `*_Template.lean` files by hand. The templates list the
external functions the model needs; when they change, update `FunsExternal.lean` to match.

## Layout

| File | |
|---|---|
| `extract.sh` | Charon + Aeneas invocation |
| `RethTrieSparse/Types.lean`, `Funs.lean` | generated model |
| `RethTrieSparse/*External_Template.lean` | generated list of external items |
| `RethTrieSparse/TypesExternal.lean`, `FunsExternal.lean`, `Model.lean` | hand-written models (trusted) |
| `RethTrieSparse/Spec/NodeArena.lean` | `NodeArena` and `BranchChild` |
| `RethTrieSparse/Spec/Encoding.lean` | the encoders, against EthLib |
| `RethTrieSparse/Axioms.lean` | trust-base check |
