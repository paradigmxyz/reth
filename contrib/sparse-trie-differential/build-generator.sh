#!/usr/bin/env bash
set -euo pipefail
: "${RIFT_GENERATOR_OUT:?RIFT_GENERATOR_OUT is required}"
: "${RIFT_GENERATOR_INPUT_FORMAT:?RIFT_GENERATOR_INPUT_FORMAT is required}"
[[ "$RIFT_GENERATOR_INPUT_FORMAT" == sparse-trie-differential-v4 ]] || { echo 'input format mismatch' >&2; exit 2; }
script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
[[ ! -e "$RIFT_GENERATOR_OUT/generator.so" ]] || { echo 'refusing to replace a generator revision' >&2; exit 2; }
# A generator never runs target code and must not share the executor's instrumented artifacts.
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER
export CARGO_TARGET_DIR="${RIFT_CACHE_DIR:-$script_dir/target}/sparse-trie-generator"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
cargo_bin=$(rustup which cargo)
export RUSTC="${RUSTC:-$(rustup which rustc)}"
"$cargo_bin" build --locked --profile fuzz --manifest-path "$script_dir/Cargo.toml" --lib
mkdir -p -- "$RIFT_GENERATOR_OUT"
cp -- "$CARGO_TARGET_DIR/fuzz/libsparse_trie_differential_workload.so" "$RIFT_GENERATOR_OUT/generator.so"
