#!/usr/bin/env python3
"""Prove runtime guard ordering against the exact retained ELF; Rift owns symbolization."""
import ctypes
import hashlib
import json
import pathlib
import shutil
import struct
import subprocess
import sys
import tarfile


class Elf:
    def __init__(self, path):
        self.data = pathlib.Path(path).read_bytes()
        header = struct.unpack_from('<16sHHIQQQIHHHHHH', self.data)
        if header[0][:6] != b'\x7fELF\x02\x01' or header[1:3] != (3, 62):
            raise ValueError('source mapping requires little-endian x86-64 ET_DYN')
        raw = [struct.unpack_from('<IIQQQQIIQQ', self.data, header[6] + i * header[11])
               for i in range(header[12])]
        strings = self.bytes(raw[header[13]])
        self.sections = {strings[s[0]:].split(b'\0', 1)[0].decode(): s for s in raw}
        self.raw_sections = raw
        self.executable = []
        for i in range(header[10]):
            p = struct.unpack_from('<IIQQQQQQ', self.data, header[5] + i * header[9])
            if p[0] == 1 and p[1] & 1:
                self.executable.append((p[3], p[3] + p[6]))

    def bytes(self, section):
        return self.data[section[4]:section[4] + section[5]]

    def build_id(self):
        data = self.bytes(self.sections['.note.gnu.build-id'])
        names, size, kind = struct.unpack_from('<III', data)
        if kind != 3 or data[12:12 + names] != b'GNU\0' or not size:
            raise ValueError('missing GNU build ID')
        offset = 12 + ((names + 3) & ~3)
        return data[offset:offset + size].hex()

    def pcs(self):
        guards, pcs = self.sections['__sancov_guards'], self.sections['__sancov_pcs']
        if guards[5] % 4 or pcs[5] != guards[5] * 4 or not guards[5]:
            raise ValueError('ELF guard/PC counts differ')
        pairs = list(struct.iter_unpack('<QQ', self.bytes(pcs)))
        addresses = [pc for pc, flags in pairs]
        if any(flags & ~1 for pc, flags in pairs):
            raise ValueError('unsupported PC flags')
        seen = set()
        for section in self.raw_sections:
            if section[1] != 4:  # SHT_RELA.
                continue
            for offset, info, addend in struct.iter_unpack('<QQq', self.bytes(section)):
                if not pcs[3] <= offset < pcs[3] + pcs[5]:
                    continue
                if (offset - pcs[3]) % 16 or offset in seen:
                    raise ValueError('invalid or duplicate PC relocation')
                seen.add(offset)
                kind, symbol = info & 0xffffffff, info >> 32
                if kind == 8 and symbol == 0:  # R_X86_64_RELATIVE.
                    value = addend
                elif kind == 1:  # R_X86_64_64, a symbol defined in this exact ELF.
                    symbols = self.raw_sections[section[6]]
                    entry = struct.unpack_from('<IBBHQQ', self.bytes(symbols), symbol * symbols[9])
                    if not entry[3]:
                        raise ValueError('PC relocation references external symbol')
                    value = entry[4] + addend
                else:
                    raise ValueError('unsupported PC relocation')
                addresses[(offset - pcs[3]) // 16] = value
        return guards, pcs, pairs, addresses


def native_map(library):
    callback = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t)
    replies = []

    @callback
    def reply(context, data, size):
        replies.append(ctypes.string_at(data, size))

    create = library.rift_workload_create_v1
    create.argtypes = [ctypes.c_void_p, ctypes.c_size_t, callback, ctypes.c_void_p]
    create.restype = ctypes.c_void_p
    call = library.rift_workload_call_v1
    call.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, callback, ctypes.c_void_p]
    call.restype = ctypes.c_int32
    destroy = library.rift_workload_destroy_v1
    destroy.argtypes = [ctypes.c_void_p]
    config = b'{"args":{},"search":{"finalize_every":1}}'
    handle = create(config, len(config), reply, None)
    if not handle or replies:
        raise ValueError(('native create failed', replies))
    try:
        request = b'{"method":"coverage-map","params":{}}'
        status = call(handle, request, len(request), reply, None)
        if status or len(replies) != 1:
            raise ValueError(('native coverage-map failed', replies))
        return json.loads(replies[0])
    finally:
        destroy(handle)


def descriptor(path):
    elf = Elf(path)
    library = ctypes.CDLL(str(pathlib.Path(path).resolve()))
    runtime = native_map(library)
    guards, pcs, pairs, addresses = elf.pcs()
    count = len(addresses)
    if runtime['coverage_size'] != count or len(runtime['pcs']) != count:
        raise ValueError('runtime/ELF map sizes differ')
    offset, bias = 0, None
    for span in runtime['spans']:
        current = span['guards'] - guards[3] - offset * 4
        if bias is not None and bias != current:
            raise ValueError('runtime guard ordering differs from ELF')
        bias = current
        if span['pcs'] != bias + pcs[3] + offset * 16:
            raise ValueError('runtime PC ordering differs from guards/ELF')
        offset += span['len']
    if offset != count:
        raise ValueError('runtime spans do not cover ELF guards')
    sites, unmapped, seen = [], [], set()
    for index, (pc, (runtime_pc, flags), (_, elf_flags)) in enumerate(zip(addresses, runtime['pcs'], pairs)):
        if flags != elf_flags or runtime_pc != (pc if pc in (0, 1) else pc + bias):
            raise ValueError('runtime PC differs from relocated ELF PC')
        if pc in (0, 1):
            unmapped.append(index)
        else:
            if pc in seen or not any(start <= pc < end for start, end in elf.executable):
                raise ValueError('aliased or non-executable PC')
            seen.add(pc)
            sites.append({'index': index, 'pc': hex(pc)})
    return {'version': 1, 'maps': [{'coverage_id': runtime['coverage_id'], 'coverage_size': count,
            'modules': [{'path': './libworkload.so', 'build_id': elf.build_id(), 'sites': sites}],
            'unmapped': unmapped}]}


def retain_sources(root, bundle, metadata):
    # The archive was constructed and verified from the same bytes used by the compiler.
    with tarfile.open(bundle / 'source.tar.gz') as archive:
        archive.extractall(bundle, filter='data')
    remaps = [{'from': str(root), 'to': './source'}]
    unavailable = []
    retained = set()
    for package in metadata['packages']:
        path = pathlib.Path(package['manifest_path']).parent.resolve()
        if path.is_relative_to(root) or path in retained:
            continue
        retained.add(path)
        destination = './sources/dependencies/' + hashlib.sha256(str(path).encode()).hexdigest()[:16]
        if any(p.is_symlink() and not p.resolve().is_relative_to(path) for p in path.rglob('*')):
            unavailable.append({'path': str(path), 'reason': 'dependency source contains an external symlink'})
            continue
        shutil.copytree(path, bundle / destination, symlinks=False)
        remaps.append({'from': str(path), 'to': destination})
    version = subprocess.check_output(['rustc', '-vV'], text=True)
    commit = next(line.split(': ', 1)[1] for line in version.splitlines() if line.startswith('commit-hash:'))
    sysroot = pathlib.Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
    rust = sysroot / 'lib/rustlib/src/rust'
    if (rust / 'library').is_dir():
        shutil.copytree(rust / 'library', bundle / 'sources/rust/library', symlinks=False)
        remaps.extend([{'from': '/rustc/' + commit, 'to': './sources/rust'},
                       {'from': str(rust), 'to': './sources/rust'}])
    else:
        unavailable.append({'path': '/rustc/' + commit, 'reason': 'matching toolchain rust-src is not installed'})
    return {'format': 'sancov-pc-table-v1', 'maps': './source-maps.json',
            'path_remap': remaps, 'unavailable_sources': unavailable}


def main():
    root, bundle, metadata_path = map(pathlib.Path, sys.argv[1:])
    result = descriptor(bundle / 'libworkload.so')
    temporary = bundle / 'source-maps.json.tmp'
    temporary.write_text(json.dumps(result, separators=(',', ':')) + '\n')
    temporary.replace(bundle / 'source-maps.json')
    config = retain_sources(root, bundle, json.loads(metadata_path.read_text()))
    (bundle / 'source-map-config.json').write_text(json.dumps(config, indent=2) + '\n')
    print('Verified exact native guard/PC map:', result['maps'][0]['coverage_size'], 'slots')


if __name__ == '__main__':
    main()
