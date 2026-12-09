#!/usr/bin/env python3
"""Check preparation and its exact compiler wrapper without compiling Rust."""
import contextlib
import hashlib
import json
import os
import pathlib
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch


class PrepareTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.wrapper = pathlib.Path(self.temporary.name) / 'wrapper.py'
        prepare = pathlib.Path(__file__).with_name('prepare.sh').read_text()
        self.wrapper.write_text(prepare.split("<<'PYWRAPPER'\n", 1)[1].split('\nPYWRAPPER', 1)[0])

    def invoke(self, args, cfg='debug_assertions\nreth_sparse_trie_coverage\nfeature="std"\n',
               rustc='/fake/rustc'):
        probe = (patch('subprocess.check_output', return_value=cfg)
                 if cfg is not None else contextlib.nullcontext())
        with patch.object(sys, 'argv', [str(self.wrapper), rustc, *args]), \
                patch('os.execvp') as execute, probe as query:
            runpy.run_path(str(self.wrapper), run_name='__main__')
            self.probe_args = query.call_args.args if cfg is not None and query.called else None
            return execute.call_args.args

    def test_sparse_buckets_and_native_instrumentation_are_target_only(self):
        flags = ['--cfg', 'reth_sparse_trie_coverage',
                 '--check-cfg=cfg(reth_sparse_trie_coverage)',
                 '-Cpasses=sancov-module', '-Cllvm-args=-sanitizer-coverage-level=3',
                 '-Cllvm-args=-sanitizer-coverage-trace-pc-guard',
                 '-Cllvm-args=-sanitizer-coverage-pc-table']
        for crate in [['--crate-name', 'reth_trie_sparse'], ['--crate-name=reth_trie_sparse']]:
            for assertions in [['-C', 'debug-assertions=on'], ['-Cdebug-assertions=on'],
                               ['--codegen', 'debug-assertions=on'],
                               ['--codegen=debug-assertions=on']]:
                args = [*crate, *assertions, '--out-dir', '/a/path-with-sancov',
                        '-C', 'opt-level=3', 'input with spaces.rs']
                self.assertEqual(self.invoke(args), ('/fake/rustc', ['/fake/rustc', *args, *flags]))
                self.assertEqual(self.probe_args, (['/fake/rustc', *args, *flags, '--print=cfg'],))
                policy = json.loads(self.wrapper.with_name('target-build-policy.json').read_text())
                self.assertIs(policy['fuzz_feature'], False)
                self.assertIs(policy['debug_assertions'], True)
                self.assertIs(policy['orphan_node_checks'], True)
        for args in [['--crate-name', 'serde', '--cfg', 'feature="std"'], ['-vV']]:
            self.assertEqual(self.invoke(args), ('/fake/rustc', ['/fake/rustc', *args]))
            self.assertIsNone(self.probe_args)

    def test_fuzz_feature_and_spoofed_assertion_cfg_are_rejected(self):
        for flags, message in [
            (['--cfg', 'feature="fuzz"'], 'reth_trie_sparse must not enable the fuzz feature'),
            (['--cfg=feature="fuzz"'], 'reth_trie_sparse must not enable the fuzz feature'),
            (['--cfg', 'debug_assertions'],
             'use -C debug-assertions=on, not --cfg debug_assertions'),
            (['--cfg=debug_assertions'],
             'use -C debug-assertions=on, not --cfg debug_assertions'),
        ]:
            with self.assertRaises(SystemExit) as error:
                self.invoke(['--crate-name', 'reth_trie_sparse', *flags])
            self.assertEqual(str(error.exception), message)
        self.assertFalse(self.wrapper.with_name('target-build-policy.json').exists())

    def test_effective_cfg_must_have_assertions_coverage_and_no_fuzz(self):
        for cfg, message in [
            ('reth_sparse_trie_coverage\n',
             'reth_trie_sparse requires debug assertions (-C debug-assertions=on)'),
            ('debug_assertions\n', 'reth_trie_sparse requires reth_sparse_trie_coverage'),
            ('debug_assertions\nreth_sparse_trie_coverage\nfeature="fuzz"\n',
             'reth_trie_sparse must not enable the fuzz feature'),
        ]:
            with self.assertRaises(SystemExit) as error:
                self.invoke(['--crate-name', 'reth_trie_sparse', '-Cdebug-assertions=on'], cfg=cfg)
            self.assertEqual(str(error.exception), message)
        self.assertFalse(self.wrapper.with_name('target-build-policy.json').exists())

    def test_actual_rustc_debug_assertion_flags_and_overrides(self):
        rustc = shutil.which('rustc')
        if rustc is None:
            self.skipTest('rustc is unavailable for --print=cfg (no compilation)')
        for flags, enabled in [
            (['-C', 'opt-level=3', '-C', 'debug-assertions=on'], True),
            (['-Copt-level=3', '-Cdebug-assertions=off'], False),
            (['--codegen=debug-assertions=on'], True),
            (['--codegen', 'debug-assertions=off'], False),
            (['-Cdebug-assertions=on', '-Cdebug-assertions=off'], False),
            (['-Cdebug-assertions=off', '-Cdebug-assertions=on'], True),
        ]:
            with self.subTest(flags=flags):
                args = ['--crate-name', 'reth_trie_sparse', *flags]
                if enabled:
                    self.assertEqual(self.invoke(args, cfg=None, rustc=rustc)[0], rustc)
                else:
                    with self.assertRaises(SystemExit) as error:
                        self.invoke(args, cfg=None, rustc=rustc)
                    self.assertEqual(str(error.exception),
                                     'reth_trie_sparse requires debug assertions (-C debug-assertions=on)')

    def test_adapter_hashes_actual_dependency_without_instrumenting_itself(self):
        target = pathlib.Path(self.temporary.name) / 'target.rlib'
        target.write_bytes(b'actual target build')
        for extern in [['--extern', f'reth_trie_sparse={target}'],
                       [f'--extern=reth_trie_sparse={target}']]:
            args = ['--crate-name', 'sparse_trie_differential_workload', *extern]
            with patch.dict(os.environ):
                self.assertEqual(self.invoke(args), ('/fake/rustc', ['/fake/rustc', *args]))
                self.assertEqual(os.environ['SPARSE_TRIE_NATIVE_COVERAGE_ID'],
                                 hashlib.sha256(target.read_bytes()).hexdigest())

    def test_external_instrumentation_and_missing_dependency_are_rejected(self):
        cases = [
            (['-Cpasses=sancov-module'],
             'external SanCov flags would instrument the adapter; remove them'),
            (['-C', 'llvm-args=-sanitizer-coverage-level=3'],
             'external SanCov flags would instrument the adapter; remove them'),
            (['--codegen=passes=sancov-module'],
             'external SanCov flags would instrument the adapter; remove them'),
            (['--codegen', 'llvm-args=-sanitizer-coverage-level=3'],
             'external SanCov flags would instrument the adapter; remove them'),
            ([], 'adapter is missing the reth_trie_sparse dependency'),
        ]
        for flags, message in cases:
            with self.assertRaises(SystemExit) as error:
                self.invoke(['--crate-name', 'sparse_trie_differential_workload', *flags])
            self.assertEqual(str(error.exception), message)

    def test_fuzz_profile_keeps_checks_symbols_and_distinct_buckets(self):
        manifest = tomllib.loads(pathlib.Path(__file__).with_name('Cargo.toml').read_text())
        self.assertEqual(manifest['dependencies']['reth-trie-sparse']['features'], ['std'])
        self.assertIn('reth-concurrency', manifest['dependencies'])
        self.assertEqual(manifest['profile']['fuzz'], {
            'inherits': 'release', 'debug': 'full', 'strip': 'none',
            'debug-assertions': True, 'overflow-checks': True,
            'panic': 'unwind', 'lto': False,
        })

    def prepare_fixture(self):
        temporary = pathlib.Path(self.temporary.name)
        root = temporary / 'source'
        workload = root / 'contrib' / 'sparse-trie-differential'
        workload.mkdir(parents=True)
        for name in ('prepare.sh', 'Cargo.toml'):
            shutil.copy2(pathlib.Path(__file__).with_name(name), workload / name)
        # Exercise preparation end to end; only external tool outputs and the native smoke
        # are synthetic. No Rust compilation or native library loading takes place.
        (workload / 'smoke.py').write_text(
            'import pathlib, sys\n'
            'assert pathlib.Path(sys.argv[1]).read_bytes() == b"fuzz-library"\n')
        (workload / 'source_map.py').write_text(
            'import json, pathlib, sys\n'
            'bundle = pathlib.Path(sys.argv[2])\n'
            'assert (bundle / "libworkload.so").read_bytes() == b"fuzz-library"\n'
            '(bundle / "source-map-config.json").write_text(json.dumps({"format":"sancov-pc-table-v1", "maps":"./source-maps.json"}))\n')
        (root / '.env').write_text('harmless untracked sentinel\n')
        (root / '.env').chmod(0o600)
        tools = temporary / 'fake tools'
        tools.mkdir()
        stub = tools / 'stub.py'
        stub.write_text('''#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
name = pathlib.Path(sys.argv[0]).name
if name == 'rustup':
    print(pathlib.Path(__file__).with_name(sys.argv[2]))
elif name == 'rustc':
    if sys.argv[1:] == ['--version']:
        print('rustc test-toolchain')
    elif '--print=cfg' in sys.argv:
        print('debug_assertions\\nfeature="std"\\nreth_sparse_trie_coverage')
    # Other rustc calls simulate a successful native compilation.
elif name == 'cargo':
    if sys.argv[1:2] == ['metadata']:
        print(json.dumps({'packages': []}))
    elif sys.argv[1:] == ['--version']:
        print('cargo test-toolchain')
    else:
        pathlib.Path(os.environ['CARGO_ARGS']).write_text(json.dumps(sys.argv[1:]))
        if not os.environ.get('REUSE_UNCHECKED_TARGET'):
            subprocess.run([os.environ['RUSTC_WRAPPER'], os.environ['RUSTC'],
                            '--crate-name', 'reth_trie_sparse', '-C', 'debug-assertions=on'], check=True)
        library = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / 'fuzz' / 'libsparse_trie_differential_workload.so'
        library.parent.mkdir(parents=True, exist_ok=True)
        library.write_bytes(b'fuzz-library')
elif name == 'git':
    if sys.argv[3] == 'ls-files':
        sys.stdout.write('contrib/sparse-trie-differential/Cargo.toml\\0'
                         'contrib/sparse-trie-differential/prepare.sh\\0'
                         'contrib/sparse-trie-differential/smoke.py\\0'
                         'contrib/sparse-trie-differential/source_map.py\\0')
        for extra in json.loads(os.environ.get('EXTRA_TRACKED', '[]')):
            sys.stdout.write(extra + '\\0')
        if '--others' in sys.argv:
            sys.stdout.write('.env\\0')
    elif sys.argv[3:] == ['rev-parse', 'HEAD']:
        marker = pathlib.Path(os.environ['SOURCE_ROOT']) / '.head'
        commit = marker.read_text() if marker.exists() else 'a' * 40
        if os.environ.get('MUTATE_HEAD_DURING_SNAPSHOT'):
            marker.write_text('b' * 40)
        print(commit)
    elif sys.argv[3:] == ['status', '--porcelain']:
        sys.stdout.write(os.environ.get('SOURCE_STATUS', ''))
    else:
        raise SystemExit('unexpected git invocation: ' + repr(sys.argv))
elif name == 'nm':
    if os.environ.get('MUTATE_SOURCE'):
        (pathlib.Path(os.environ['SOURCE_ROOT']) / 'contrib/sparse-trie-differential/Cargo.toml').write_text('changed after compilation\\n')
    if os.environ.get('MUTATE_HEAD'):
        (pathlib.Path(os.environ['SOURCE_ROOT']) / '.head').write_text('b' * 40)
    for backend in ('arena', 'arena_persistent'):
        for index in range(28674):
            print(f'reth_trie_sparse::{backend}::sparse_guidance::coverage_arm::<{index}>')
elif name == 'ldd':
    if os.environ.get('NATIVE_LIBRARY'):
        print('libtest.so => ' + os.environ['NATIVE_LIBRARY'] + ' (0x1234)')
else:
    raise SystemExit('unexpected tool: ' + name)
''')
        for name in ('cargo', 'rustc', 'rustup', 'git', 'nm', 'ldd'):
            executable = tools / name
            shutil.copy2(stub, executable)
            executable.chmod(0o755)
        config = temporary / 'config.json'
        config.write_text('{}')
        args_file = temporary / 'cargo-args.json'
        run_dir = temporary / 'prepared'
        target_dir = temporary / 'target'
        environment = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ['PATH'],
                           RUN_DIR=str(run_dir), CARGO_TARGET_DIR=str(target_dir),
                           CARGO_ARGS=str(args_file), SOURCE_ROOT=str(root))
        for name in ('RUSTC', 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER'):
            environment.pop(name, None)
        return workload, config, environment, args_file, run_dir, target_dir

    def run_prepare(self, workload, config, environment):
        return subprocess.run(['bash', str(workload / 'prepare.sh'),
                               '--workload-config', str(config)], env=environment,
                              capture_output=True, text=True, umask=0o022)

    def test_untracked_source_is_not_retained(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        bundle = run_dir / 'execution'
        with tarfile.open(bundle / 'source.tar.gz') as archive:
            self.assertNotIn('source/.env', archive.getnames())

    def test_bundle_is_private(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        native = pathlib.Path(self.temporary.name) / 'libtest.so'
        native.write_bytes(b'harmless native dependency sentinel')
        native.chmod(0o644)
        environment['NATIVE_LIBRARY'] = str(native)
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for path in [run_dir, *run_dir.rglob('*')]:
            self.assertEqual(path.stat().st_mode & 0o077, 0, str(path))

    def test_private_umask_does_not_weaken_caller_restrictions(self):
        prepare = pathlib.Path(__file__).with_name('prepare.sh').read_text()
        policy = next(line for line in prepare.splitlines() if line.startswith('umask '))
        result = subprocess.run(['bash', '-c', policy + '; umask'], umask=0o477,
                                capture_output=True, text=True, check=True)
        self.assertEqual(result.stdout, '0477\n')

    def test_source_change_after_compilation_is_rejected(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        environment['MUTATE_SOURCE'] = '1'
        result = self.run_prepare(workload, config, environment)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def test_head_change_after_compilation_is_rejected(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        environment['MUTATE_HEAD'] = '1'
        result = self.run_prepare(workload, config, environment)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def test_head_change_during_snapshot_is_rejected(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        environment['MUTATE_HEAD_DURING_SNAPSHOT'] = '1'
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def archive_hook(self, environment, restore=False):
        hooks = pathlib.Path(self.temporary.name) / 'hooks'
        hooks.mkdir()
        (hooks / 'sitecustomize.py').write_text('''import os, pathlib, tarfile
original = tarfile.TarFile.addfile
def addfile(self, info, fileobj=None):
    if info.name.endswith('/Cargo.toml'):
        source = pathlib.Path(os.environ['SOURCE_ROOT']) / 'contrib/sparse-trie-differential/Cargo.toml'
        data = source.read_bytes()
        source.write_bytes(b'X' * len(data))
        try:
            return original(self, info, fileobj)
        finally:
            if os.environ.get('RESTORE_SOURCE'):
                source.write_bytes(data)
    return original(self, info, fileobj)
tarfile.TarFile.addfile = addfile
''')
        environment['PYTHONPATH'] = str(hooks)
        if restore:
            environment['RESTORE_SOURCE'] = '1'

    def test_source_change_during_archive_is_rejected(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        self.archive_hook(environment)
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def test_archive_uses_hashed_bytes_even_if_source_changes_and_reverts(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        self.archive_hook(environment, restore=True)
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with tarfile.open(run_dir / 'execution' / 'source.tar.gz') as archive:
            archived = archive.extractfile('source/contrib/sparse-trie-differential/Cargo.toml').read()
        self.assertEqual(archived, (workload / 'Cargo.toml').read_bytes())

    def test_actual_archive_bytes_must_match_recorded_digest(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        hooks = pathlib.Path(self.temporary.name) / 'hooks'
        hooks.mkdir()
        (hooks / 'sitecustomize.py').write_text('''import io, tarfile
original = tarfile.TarFile.addfile
def addfile(self, info, fileobj=None):
    if info.name.endswith('/Cargo.toml'):
        fileobj = io.BytesIO(b'X' * info.size)
    return original(self, info, fileobj)
tarfile.TarFile.addfile = addfile
''')
        environment['PYTHONPATH'] = str(hooks)
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def test_source_change_during_smoke_is_rejected(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        with (workload / 'smoke.py').open('a') as smoke:
            smoke.write('pathlib.Path(__file__).with_name("Cargo.toml").write_text("changed during smoke")\n')
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(),
                         'source changed during preparation; prepare a fresh session from a stable checkout')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())
        self.assertFalse((run_dir / 'execution' / 'fuzz-session.json').exists())

    def test_dirty_tracked_source_and_safe_symlinks_are_retained(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        with (workload / 'Cargo.toml').open('a') as manifest:
            manifest.write('\n# dirty tracked source.\n')
        (workload / 'Cargo.toml').chmod(0o600)
        root = pathlib.Path(environment['SOURCE_ROOT'])
        (root / 'link').symlink_to('contrib/sparse-trie-differential/Cargo.toml')
        environment['EXTRA_TRACKED'] = json.dumps(['link', 'deleted', 'target/generated',
                                                 '__pycache__/generated', '.git/config'])
        for name in ('target/generated', '__pycache__/generated', '.git/config'):
            path = root / name
            path.parent.mkdir(exist_ok=True)
            path.write_text('harmless excluded sentinel')
        environment['SOURCE_STATUS'] = ' M contrib/sparse-trie-differential/Cargo.toml\n D deleted\n'
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        bundle = run_dir / 'execution'
        provenance = json.loads((bundle / 'build-info.json').read_text())
        self.assertEqual(provenance['source_commit'], 'a' * 40)
        self.assertEqual(provenance['source_status'], environment['SOURCE_STATUS'])
        digest = hashlib.sha256()
        with tarfile.open(bundle / 'source.tar.gz') as archive:
            members = archive.getmembers()
            self.assertEqual([member.name for member in members], [
                'source/contrib/sparse-trie-differential/Cargo.toml',
                'source/contrib/sparse-trie-differential/prepare.sh',
                'source/contrib/sparse-trie-differential/smoke.py',
                'source/contrib/sparse-trie-differential/source_map.py', 'source/link'])
            self.assertEqual(members[0].mode, 0o600)
            self.assertEqual(archive.extractfile(members[0]).read(),
                             (workload / 'Cargo.toml').read_bytes())
            for member in members:
                data = member.linkname.encode() if member.issym() else archive.extractfile(member).read()
                digest.update(member.name.removeprefix('source/').encode() + b'\0' + member.type +
                              member.mode.to_bytes(4, 'big') + hashlib.sha256(data).digest())
        self.assertEqual(digest.hexdigest(), provenance['source_tree_sha256'])
        self.assertEqual(provenance['sha256']['source.tar.gz'],
                         hashlib.sha256((bundle / 'source.tar.gz').read_bytes()).hexdigest())

    def test_source_symlink_cannot_escape_checkout(self):
        workload, config, environment, _, run_dir, _ = self.prepare_fixture()
        outside = pathlib.Path(self.temporary.name) / 'outside'
        outside.write_text('harmless outside sentinel')
        (pathlib.Path(environment['SOURCE_ROOT']) / 'link').symlink_to(outside)
        environment['EXTRA_TRACKED'] = '["link"]'
        result = self.run_prepare(workload, config, environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr.strip(), 'source symlink escapes checkout: source/link')
        self.assertFalse((run_dir / 'fuzz-session.json').exists())

    def test_prepare_builds_copies_and_records_fuzz_profile(self):
        workload, config, environment, args_file, run_dir, target_dir = self.prepare_fixture()
        temporary = pathlib.Path(self.temporary.name)
        result = subprocess.run(['bash', str(workload / 'prepare.sh'),
                                 '--workload-config', str(config)], env=environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads(args_file.read_text()), [
            'rustc', '--locked', '--profile', 'fuzz', '--manifest-path',
            str(workload / 'Cargo.toml'), '--lib', '--',
            '-C', 'link-arg=-Wl,-rpath,$ORIGIN/lib', '-C', 'link-arg=-Wl,-Bsymbolic-functions',
            '-C', 'link-arg=-Wl,--build-id=sha1',
        ])
        self.assertFalse((target_dir / 'release').exists())
        bundle = run_dir / 'execution'
        self.assertEqual((bundle / 'libworkload.so').read_bytes(), b'fuzz-library')
        provenance = json.loads((bundle / 'build-info.json').read_text())
        self.assertEqual(provenance['profile'], 'fuzz')
        coverage = provenance['coverage']
        self.assertEqual(coverage['kind'], 'llvm-sancov-trace-pc-guard')
        self.assertIs(coverage['fuzz_feature'], False)
        self.assertIs(coverage['debug_assertions'], True)
        self.assertIs(coverage['orphan_node_checks'], True)
        self.assertIs(coverage['reth_sparse_trie_coverage'], True)
        self.assertEqual(coverage['bucket_arms'], {'arena': 28674, 'arena_persistent': 28674})
        self.assertEqual(coverage['rustc_args'][:4],
                         ['--crate-name', 'reth_trie_sparse', '-C', 'debug-assertions=on'])
        self.assertEqual(coverage['rustc_cfg'],
                         ['debug_assertions', 'feature="std"', 'reth_sparse_trie_coverage'])
        self.assertIn('target-build-policy.json', provenance['sha256'])
        self.assertEqual(json.loads((run_dir / 'fuzz-session.json').read_text()),
                         {'version': 2, 'execution_bundle': 'execution'})
        # Reused artifacts without a checked target invocation cannot assert provenance.
        unchecked = temporary / 'unchecked'
        environment.update(RUN_DIR=str(unchecked), REUSE_UNCHECKED_TARGET='1')
        result = subprocess.run(['bash', str(workload / 'prepare.sh'),
                                 '--workload-config', str(config)], env=environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.strip(),
                         'target compile policy missing; prepare with a fresh CARGO_TARGET_DIR')
        self.assertFalse((unchecked / 'execution' / 'build-info.json').exists())
        self.assertFalse((unchecked / 'fuzz-session.json').exists())


if __name__ == '__main__':
    unittest.main()
