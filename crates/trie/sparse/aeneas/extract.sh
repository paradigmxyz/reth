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

# The shared iterator uses adapters over nested borrows.
m='crate::arena::node_arena::_'
trie='{impl crate::traits::SparseTrie for crate::arena::ArenaParallelSparseTrie}'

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
  --start-from 'crate::arena::_::remove_pruned_node' \
  --start-from 'crate::arena::_::reveal_nodes' \
  --start-from 'crate::arena::_::prune' \
  --start-from 'crate::arena::_::update_cached_rlp' \
  --start-from 'crate::arena::_::upsert_leaf' \
  --start-from 'crate::arena::_::remove_leaf' \
  --start-from 'crate::arena::_::update_leaves' \
  --start-from 'crate::arena::_::split_and_insert_leaf' \
  --start-from 'crate::arena::_::collapse_branch' \
  --start-from 'crate::arena::_::maybe_collapse_or_remove_branch' \
  --start-from 'crate::arena::cursor::_::seek' \
  --start-from '{impl core::default::Default for crate::arena::ArenaParallelSparseTrie}::default' \
  --start-from "${trie}::set_root" \
  --start-from "${trie}::root" \
  --opaque "$trie" \
  --include "${trie}::set_root" \
  --include "${trie}::set_updates" \
  --include "${trie}::root" \
  --include "${trie}::update_subtrie_hashes" \
  --opaque 'crate::arena::_::map_in_parallel' \
  --opaque '{impl core::fmt::Debug for _}' \
  --opaque '{impl core::clone::Clone for _}' \
  --exclude "$m::iter" \
  -- -p reth-trie-sparse --config "patch.crates-io.tracing.path=\"$here/stubs/tracing\""

aeneas -backend lean -dest "$out/lean" -split-files -no-progress-bar -abort-on-error -filter-trait-methods \
  "$out/RethTrieSparse.llbc"

# Aeneas keeps Rust's local names; a local called `arena` shadows the `arena` namespace of the
# generated definitions in Lean. Rename such locals.
perl -pi -e 's{(?<![:\w./])arena(?![\w.:/])}{arena_}g' "$out/lean/Funs.lean" "$out/lean/Types.lean"

# Expand the generated epoch abbreviation in the parallel closure, and strip the
# trailing blank line Aeneas writes after the last declaration in each template.
perl -pi -e 's/\btne\b/epoch/g' "$out/lean/Funs.lean"
perl -0777 -pi -e 's/\n+\z/\n/' "$out"/lean/*_Template.lean

mkdir -p "$here/RethTrieSparse"
cp "$out/lean/Types.lean" "$out/lean/Funs.lean" "$here/RethTrieSparse/"
cp "$out/lean/TypesExternal_Template.lean" "$out/lean/FunsExternal_Template.lean" "$here/RethTrieSparse/"
