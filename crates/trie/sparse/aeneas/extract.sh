#!/usr/bin/env bash
# Regenerates RethTrieSparse/{Types,Funs}.lean from the Rust sources of reth-trie-sparse.
#
# Requires `charon` and `aeneas` on PATH, at the versions pinned in ./charon-pin and lakefile.lean.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

# Items of `NodeArena` that are not modelled. Aeneas can't translate the iterator adapters
# (closures over nested borrows), so they are left out, along with the functions that use them.
m='crate::arena::node_arena::_'

cd "$here/.."
# Charon's options aren't part of cargo's fingerprint: force it to re-run.
touch src/lib.rs
charon cargo --preset=aeneas --dest-file "$out/RethTrieSparse.llbc" \
  --start-from 'crate::arena::node_arena' \
  --start-from 'crate::arena::_::encode_leaf' \
  --start-from 'crate::arena::_::encode_blinded_extension' \
  --opaque '{impl core::fmt::Debug for _}' \
  --opaque '{impl core::clone::Clone for _}' \
  --opaque 'crate::arena::ArenaSparseSubtrie' \
  --exclude "$m::iter" --exclude "$m::iter_mut" \
  --opaque "$m::sweep_blinded" --opaque "$m::adopt_blinded" --opaque "$m::mark" \
  -- -p reth-trie-sparse

aeneas -backend lean -dest "$out/lean" -split-files -no-progress-bar -abort-on-error \
  "$out/RethTrieSparse.llbc"

# Aeneas keeps Rust's local names; a local called \`arena\` shadows the \`arena\` namespace of the
# generated definitions in Lean. Rename such locals.
perl -pi -e 's{(?<![:\w./])arena(?![\w.:/])}{arena_}g' "$out/lean/Funs.lean" "$out/lean/Types.lean"

mkdir -p "$here/RethTrieSparse"
cp "$out/lean/Types.lean" "$out/lean/Funs.lean" "$here/RethTrieSparse/"
cp "$out/lean/TypesExternal_Template.lean" "$out/lean/FunsExternal_Template.lean" "$here/RethTrieSparse/"
