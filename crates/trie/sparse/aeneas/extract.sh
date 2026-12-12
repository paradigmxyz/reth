#!/usr/bin/env bash
# Regenerates RethTrieSparse/{Types,Funs}.lean from the Rust sources of reth-trie-sparse.
#
# Requires `charon` and `aeneas` on PATH, at the versions pinned in ./charon-pin and lakefile.lean.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../../.." && pwd)
out=$(mktemp -d)
# The `tracing` patch below rewrites Cargo.lock; put it back afterwards.
cp "$root/Cargo.lock" "$out/Cargo.lock"
trap 'cp "$out/Cargo.lock" "$root/Cargo.lock"; rm -rf "$out"' EXIT

# Items of `NodeArena` that are not modelled. Aeneas can't translate the iterator adapters
# (closures over nested borrows), so they are left out, along with the functions that use them.
m='crate::arena::node_arena::_'

cd "$here/.."
# Charon's options aren't part of cargo's fingerprint: force it to re-run.
touch src/lib.rs
# - `tracing` is replaced by a no-op stand-in (./stubs), so logging is not part of the model.
# - Debug assertions are off, as in release builds.
charon cargo --preset=aeneas --dest-file "$out/RethTrieSparse.llbc" \
  --rustc-arg=-Cdebug-assertions=off \
  --start-from 'crate::arena::node_arena' \
  --start-from 'crate::arena::_::encode_leaf' \
  --start-from 'crate::arena::_::encode_blinded_extension' \
  --start-from 'crate::arena::_::update_cached_rlp' \
  --start-from 'crate::arena::_::upsert_leaf' \
  --start-from 'crate::arena::_::remove_leaf' \
  --start-from 'crate::arena::_::update_leaves' \
  --start-from 'crate::arena::_::split_and_insert_leaf' \
  --start-from 'crate::arena::_::collapse_branch' \
  --start-from 'crate::arena::_::maybe_collapse_or_remove_branch' \
  --start-from 'crate::arena::cursor::_::seek' \
  --start-from '{impl crate::traits::SparseTrie for crate::arena::ArenaParallelSparseTrie}::root' \
  --opaque '{impl crate::traits::SparseTrie for crate::arena::ArenaParallelSparseTrie}' --include '{impl crate::traits::SparseTrie for crate::arena::ArenaParallelSparseTrie}::root' --include '{impl crate::traits::SparseTrie for crate::arena::ArenaParallelSparseTrie}::update_subtrie_hashes' \
  --opaque 'crate::arena::_::hash_subtries_in_parallel' \
  --opaque 'crate::arena::blinded_proof_parent' \
  --opaque '{impl core::fmt::Debug for _}' \
  --opaque '{impl core::clone::Clone for _}' \
  --exclude "$m::iter" --exclude "$m::iter_mut" \
  --opaque "$m::sweep_blinded" --opaque "$m::adopt_blinded" --opaque "$m::mark" \
  -- -p reth-trie-sparse --config "patch.crates-io.tracing.path=\"$here/stubs/tracing\""

aeneas -backend lean -dest "$out/lean" -split-files -no-progress-bar -abort-on-error -filter-trait-methods \
  "$out/RethTrieSparse.llbc"

# Aeneas keeps Rust's local names; a local called `arena` shadows the `arena` namespace of the
# generated definitions in Lean. Rename such locals.
perl -pi -e 's{(?<![:\w./])arena(?![\w.:/])}{arena_}g' "$out/lean/Funs.lean" "$out/lean/Types.lean"

mkdir -p "$here/RethTrieSparse"
cp "$out/lean/Types.lean" "$out/lean/Funs.lean" "$here/RethTrieSparse/"
cp "$out/lean/TypesExternal_Template.lean" "$out/lean/FunsExternal_Template.lean" "$here/RethTrieSparse/"
