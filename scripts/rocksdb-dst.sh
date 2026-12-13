#!/usr/bin/env bash
# Linux: requires access to the fork, CMake, a C++17 compiler, liblz4-dev and libzstd-dev.
# Run without arguments for the provider probes, or pass a Cargo subcommand and arguments.
set -euo pipefail

cd "$(dirname "$0")/.."
# Based on librocksdb-sys 0.17.3+10.4.2's submodule, 410c5623195ecbe4699b9b5a5f622c7325cec6fe.
rev=6a89a21f5f11f4a8c3266a187406d49794fcbfac
work="$PWD/target/rocksdb-dst/$rev"
src="$work/src"
build="$work/build"

if [[ ! -d "$src/.git" ]]; then
    git init -q "$src"
fi
if ! git -C "$src" cat-file -e "$rev^{commit}" 2>/dev/null; then
    git -C "$src" fetch --depth=1 https://github.com/paradigmxyz/rocksdb.git "$rev"
fi
if ! git -C "$src" rev-parse --verify --quiet HEAD >/dev/null; then
    git -C "$src" checkout -q -b "build-$rev" "$rev"
fi
if [[ "$(git -C "$src" rev-parse HEAD)" != "$rev" ]]; then
    echo "Unexpected RocksDB revision in $src" >&2
    exit 1
fi
if [[ -n "$(git -C "$src" status --porcelain)" ]]; then
    echo "Expected a clean RocksDB checkout at $src" >&2
    exit 1
fi

cmake -S "$src" -B "$build" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_CXX_FLAGS_RELEASE="-O0 -DNDEBUG" -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DWITH_LZ4=ON -DWITH_ZSTD=ON -DWITH_GFLAGS=OFF -DROCKSDB_BUILD_SHARED=OFF \
    -DWITH_TESTS=OFF -DWITH_BENCHMARK_TOOLS=OFF -DWITH_TOOLS=OFF \
    -DWITH_CORE_TOOLS=OFF -DWITH_TRACE_TOOLS=OFF -DFAIL_ON_WARNINGS=OFF
cmake --build "$build" --target rocksdb --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-4}"

# Keep Cargo's normal dependency graph public. librocksdb-sys skips its bundled
# build when given the matching static archive and headers.
export ROCKSDB_LIB_DIR="$build" ROCKSDB_STATIC=1 ROCKSDB_INCLUDE_DIR="$src/include"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--cfg dst -l stdc++"
if (( $# == 0 )); then
    set -- test --locked -p reth-provider --features fuzz,test-utils --lib rocksdb -- --test-threads=2
fi
exec cargo "$@"
