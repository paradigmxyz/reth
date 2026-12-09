#!/usr/bin/env bash
# Build the exact source tree supplied by the workload's pinned Git checkout.
set -euo pipefail
umask "$(printf '%04o' "$(( $(umask) | 0077 ))")"

if [[ $# != 2 || $1 != --workload-config ]]; then
    echo 'usage: prepare.sh --workload-config /absolute/config.json' >&2
    exit 2
fi
: "${RUN_DIR:?RUN_DIR must be the retained run inputs directory}"
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
root=$(cd -- "$script_dir/../.." && pwd -P)
mkdir -p -- "$RUN_DIR"
run_dir=$(cd -- "$RUN_DIR" && pwd -P)
case "$run_dir/" in "$root/"*) echo 'RUN_DIR must be outside the source checkout' >&2; exit 2;; esac
python3 - "$2" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    config = json.load(f)
if config != {}:
    raise SystemExit('workload_config must be {}')
PY
bundle="$run_dir/execution"
if [[ -e "$bundle" || -e "$run_dir/fuzz-session.json" ]]; then
    echo 'refusing to replace an existing prepared session' >&2
    exit 2
fi
mkdir -- "$bundle"
mkdir -- "$bundle/lib"

# Use the same tracked-file selection and bytes for build checks and the retained archive.
cat > "$bundle/source-snapshot.py" <<'PYSOURCE'
import hashlib, io, json, pathlib, stat, subprocess, sys, tarfile

root = pathlib.Path(sys.argv[1])
bundle = pathlib.Path(__file__).parent

def update_digest(digest, name, info, data):
    digest.update(name.encode() + b'\0' + info.type +
                  info.mode.to_bytes(4, 'big') + hashlib.sha256(data).digest())

def source_info(archive=None):
    commit = subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'],
                                     text=True).strip()
    names = subprocess.check_output(['git', '-C', str(root), 'ls-files', '-z', '--cached'])
    digest = hashlib.sha256()
    for name in sorted(set(names.decode().split('\0')) - {''}):
        if any(part in {'.git', 'target', '__pycache__'}
               for part in pathlib.PurePosixPath(name).parts):
            continue
        path = root / name
        try:
            metadata = path.lstat()
        except FileNotFoundError:
            continue  # Preserve tracked deletions in dirty worktrees.
        if not path.resolve().is_relative_to(root):
            raise SystemExit('source symlink escapes checkout: source/' + name)
        info = tarfile.TarInfo('source/' + name)
        info.mode = stat.S_IMODE(metadata.st_mode)
        info.mtime = metadata.st_mtime
        if stat.S_ISLNK(metadata.st_mode):
            info.type = tarfile.SYMTYPE
            info.linkname = str(path.readlink())
            if not (path.parent / info.linkname).resolve().is_relative_to(root):
                raise SystemExit('source symlink escapes checkout: source/' + name)
            data = info.linkname.encode()
        elif stat.S_ISREG(metadata.st_mode):
            data = path.read_bytes()
            info.size = len(data)
        else:
            continue
        update_digest(digest, name, info, data)
        if archive is not None:
            # Archive the bytes just hashed, not a second read of the live checkout.
            archive.addfile(info, io.BytesIO(data) if info.isfile() else None)
    if subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'], text=True).strip() != commit:
        raise SystemExit('source changed during preparation; prepare a fresh session from a stable checkout')
    return {'source_commit': commit, 'source_tree_sha256': digest.hexdigest()}

def check(actual, expected):
    if actual != {key: expected[key] for key in actual}:
        raise SystemExit('source changed during preparation; prepare a fresh session from a stable checkout')

if sys.argv[2] == 'record':
    info = source_info()
    info['source_status'] = subprocess.check_output(
        ['git', '-C', str(root), 'status', '--porcelain'], text=True)
    print(json.dumps(info))
else:
    expected = json.loads((bundle / 'source-info.json').read_text())
    if sys.argv[2] == 'archive':
        with tarfile.open(bundle / 'source.tar.gz', 'w:gz') as archive:
            check(source_info(archive), expected)
        # Verify the completed archive itself, independently of the live checkout.
        digest = hashlib.sha256()
        with tarfile.open(bundle / 'source.tar.gz', 'r:gz') as archive:
            for info in archive:
                data = info.linkname.encode() if info.issym() else archive.extractfile(info).read()
                update_digest(digest, info.name.removeprefix('source/'), info, data)
        check({'source_tree_sha256': digest.hexdigest()}, expected)
    check(source_info(), expected)
PYSOURCE
python3 "$bundle/source-snapshot.py" "$root" record > "$bundle/source-info.json"

# The independent crate resolves public path dependencies only. No private Git source is needed.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/sparse-trie-differential-sancov}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
# Scope LLVM instrumentation to the target crate: never instrument the adapter/core driver.
# Keep this wrapper with the execution bundle so its precise build policy is reproducible.
if [[ -n ${RUSTC_WRAPPER:-} || -n ${RUSTC_WORKSPACE_WRAPPER:-} ]]; then
    echo 'prepare.sh requires control of RUSTC_WRAPPER and RUSTC_WORKSPACE_WRAPPER' >&2
    exit 2
fi
cat > "$bundle/rustc-wrapper.py" <<'PYWRAPPER'
#!/usr/bin/env python3
import hashlib
import json
import os
import pathlib
import subprocess
import sys

rustc, *args = sys.argv[1:]
# Preserve every original argument, including separate/equal flag forms and the real rustc.
def values(flag):
    for index, arg in enumerate(args):
        if arg == flag and index + 1 < len(args):
            yield args[index + 1]
        elif arg.startswith(flag + '='):
            yield arg[len(flag) + 1:]

codegen = [arg for index, arg in enumerate(args)
           if arg.startswith('-C') or (index > 0 and args[index - 1] == '-C')]
codegen += list(values('--codegen'))
if any('sanitizer-coverage' in arg or 'sancov' in arg for arg in codegen):
    raise SystemExit('external SanCov flags would instrument the adapter; remove them')
crate = next(values('--crate-name'), None)
if crate == 'reth_trie_sparse':
    if 'feature="fuzz"' in values('--cfg'):
        raise SystemExit('reth_trie_sparse must not enable the fuzz feature')
    # A manually supplied built-in cfg could conceal disabled codegen assertions.
    if any(value.strip() == 'debug_assertions' for value in values('--cfg')):
        raise SystemExit('use -C debug-assertions=on, not --cfg debug_assertions')
    args += ['--cfg', 'reth_sparse_trie_coverage',
             '--check-cfg=cfg(reth_sparse_trie_coverage)',
             '-Cpasses=sancov-module', '-Cllvm-args=-sanitizer-coverage-level=3',
             '-Cllvm-args=-sanitizer-coverage-trace-pc-guard',
             '-Cllvm-args=-sanitizer-coverage-pc-table']
    # Ask rustc about the effective flags, including split/compact forms and overrides.
    # --print=cfg does not compile or emit artifacts. Never infer assertions from the
    # profile name: command-line/environment overrides can disable them.
    probe_env = {key: value for key, value in os.environ.items() if key != 'CARGO_MAKEFLAGS'}
    cfg = set(subprocess.check_output([rustc, *args, '--print=cfg'],
                                      text=True, env=probe_env).splitlines())
    if 'feature="fuzz"' in cfg:
        raise SystemExit('reth_trie_sparse must not enable the fuzz feature')
    if 'debug_assertions' not in cfg:
        raise SystemExit('reth_trie_sparse requires debug assertions (-C debug-assertions=on)')
    if 'reth_sparse_trie_coverage' not in cfg:
        raise SystemExit('reth_trie_sparse requires reth_sparse_trie_coverage')
    policy = {'kind': 'llvm-sancov-trace-pc-guard', 'crate': crate,
              'adapter_instrumented': False, 'fuzz_feature': False,
              'debug_assertions': True, 'orphan_node_checks': True,
              'reth_sparse_trie_coverage': True,
              'rustc_args': args, 'rustc_cfg': sorted(cfg)}
    pathlib.Path(__file__).with_name('target-build-policy.json').write_text(
        json.dumps(policy, indent=2) + '\n')
elif crate == 'sparse_trie_differential_workload':
    target = next((value.split('=', 1)[1] for value in values('--extern')
                   if value.startswith('reth_trie_sparse=')), None)
    if target is None:
        raise SystemExit('adapter is missing the reth_trie_sparse dependency')
    os.environ['SPARSE_TRIE_NATIVE_COVERAGE_ID'] = hashlib.sha256(
        pathlib.Path(target).read_bytes()).hexdigest()
os.execvp(rustc, [rustc, *args])
PYWRAPPER
chmod +x "$bundle/rustc-wrapper.py"
export RUSTC_WRAPPER="$bundle/rustc-wrapper.py"
# This is native compilation on the execution machine, not a prebuilt registry upload.
# Bind local functions so a fuzz host's own SanCov callback cannot steal our guards.
# Resolve the active toolchain directly when rustup is available. Host Cargo dispatch shims
# can replace RUSTC_WRAPPER, which would silently remove the target-only instrumentation.
if command -v rustup >/dev/null 2>&1; then
    cargo_bin=$(rustup which cargo)
    export RUSTC="${RUSTC:-$(rustup which rustc)}"
else
    cargo_bin=$(command -v cargo)
fi
"$cargo_bin" rustc --locked --profile fuzz --manifest-path "$script_dir/Cargo.toml" --lib -- \
    -C 'link-arg=-Wl,-rpath,$ORIGIN/lib' -C link-arg=-Wl,-Bsymbolic-functions -C link-arg=-Wl,--build-id=sha1
python3 "$bundle/source-snapshot.py" "$root" check
cp -- "$CARGO_TARGET_DIR/fuzz/libsparse_trie_differential_workload.so" "$bundle/libworkload.so"

"$cargo_bin" metadata --locked --format-version 1 --manifest-path "$script_dir/Cargo.toml" > "$bundle/cargo-metadata.json"

# Retain the native dependencies and exact source needed to inspect or rebuild this execution.
python3 - "$bundle" "$root" <<'PY'
import hashlib, json, pathlib, shutil, subprocess, sys
bundle, root = map(pathlib.Path, sys.argv[1:3])
# Only the target wrapper's successful effective-cfg check can establish these claims.
# Fail closed if Cargo reused an unchecked cached artifact without invoking the wrapper.
policy_path = bundle / 'target-build-policy.json'
if not policy_path.is_file():
    raise SystemExit('target compile policy missing; prepare with a fresh CARGO_TARGET_DIR')
coverage = json.loads(policy_path.read_text())
expected = {'kind': 'llvm-sancov-trace-pc-guard', 'crate': 'reth_trie_sparse',
            'adapter_instrumented': False, 'fuzz_feature': False,
            'debug_assertions': True, 'orphan_node_checks': True,
            'reth_sparse_trie_coverage': True}
if any(coverage.get(key) != value for key, value in expected.items()):
    raise SystemExit('target build policy was not verified')
symbols = subprocess.check_output(
    ['nm', '--defined-only', '--demangle', str(bundle / 'libworkload.so')], text=True)
# Fail closed if either cfg-gated bank was omitted or optimized out of the actual library.
bucket_arms = {
    backend: sum(f'reth_trie_sparse::{backend}::sparse_guidance::coverage_arm::<' in line
                 for line in symbols.splitlines())
    for backend in ('arena', 'arena_persistent')
}
if any(count != 28674 for count in bucket_arms.values()):
    raise SystemExit(f'missing sparse-trie coverage bucket bodies: {bucket_arms}')
coverage['bucket_arms'] = bucket_arms
linked = subprocess.check_output(['ldd', str(bundle / 'libworkload.so')], text=True)
if 'not found' in linked:
    raise SystemExit('unresolved native dependency:\n' + linked)
for line in linked.splitlines():
    fields = line.strip().split()
    path = fields[2] if len(fields) >= 3 and fields[1] == '=>' else (fields[0] if fields else '')
    if path.startswith('/'):
        shutil.copyfile(path, bundle / 'lib' / pathlib.Path(path).name, follow_symlinks=True)
(bundle / 'native-dependencies.txt').write_text(linked)
# Recheck both the archived bytes and live checkout after native dependency inspection.
result = subprocess.run([sys.executable, str(bundle / 'source-snapshot.py'), str(root), 'archive'])
if result.returncode:
    raise SystemExit(result.returncode)
subprocess.run([sys.executable, str(root / 'contrib/sparse-trie-differential/source_map.py'),
                str(root), str(bundle), str(bundle / 'cargo-metadata.json')], check=True)
source = json.loads((bundle / 'source-info.json').read_text())
files = {str(p.relative_to(bundle)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in bundle.rglob('*') if p.is_file()}
provenance = {**source, 'profile': 'fuzz',
              'rustc': subprocess.check_output(['rustc', '--version'], text=True).strip(),
              'cargo': subprocess.check_output(['cargo', '--version'], text=True).strip(),
              'coverage': coverage,
              'sha256': files}
(bundle / 'build-info.json').write_text(json.dumps(provenance, indent=2) + '\n')
PY
python3 "$script_dir/smoke.py" "$bundle/libworkload.so"
python3 "$bundle/source-snapshot.py" "$root" check
python3 - "$bundle" <<'PYSESSION'
import json, pathlib, sys
bundle = pathlib.Path(sys.argv[1])
session = {'version': 2, 'library': './libworkload.so', 'args': {},
           'search': {'max_seeds': 0, 'finalize_every': 1, 'corpus_injection_every': 100},
           'source_map': json.loads((bundle / 'source-map-config.json').read_text()),
           'generator': {'manifest': './generator.json', 'input_format': 'sparse-trie-differential-v4'}}
# A missing manifest means the immutable workload remains the baseline until a revision is published.
(bundle / 'fuzz-session.json').write_text(json.dumps(session, indent=2) + '\n')
PYSESSION
printf '%s\n' '{"version":2,"execution_bundle":"execution"}' > "$run_dir/fuzz-session.json"
echo "Prepared native session: $run_dir/fuzz-session.json"
