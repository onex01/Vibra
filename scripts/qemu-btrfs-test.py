#!/usr/bin/env python3
"""Read mkfs.btrfs fixtures through the kernel; inject metadata/data damage."""
import hashlib
import os
from pathlib import Path
import re
import struct
import subprocess as sp
import tempfile
import time

BUILD = Path(os.getenv('BTRFS_TEST_BUILD', 'build'))
PROMPT = b'vibra:/>'
SIZE = 128 * 1024 * 1024
SUPER = 65536
SECTOR = 4096
HEADER = 101


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').digest()


def check(path, ok=True):
    status = sp.run(['btrfs', 'check', '--readonly', '--check-data-csum', path],
                    stdout=sp.PIPE, stderr=sp.STDOUT)
    if (status.returncode == 0) != ok:
        raise RuntimeError(status.stdout.decode(errors='replace'))


def corrupt(path, at):
    with path.open('r+b') as image:
        image.seek(at)
        b = image.read(1)
        assert b
        image.seek(at)
        image.write(bytes([b[0] ^ 0xff]))


def physical_offsets(path, logical):
    mapping = sp.check_output(['btrfs-map-logical', '-l', str(logical), path], stderr=sp.STDOUT)
    offsets = [int(value) for value in re.findall(rb'physical\s+(\d+)', mapping)]
    assert offsets, mapping
    return offsets


def crc32c(data):
    crc = 0xffffffff
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ (0x82f63b78 if crc & 1 else 0)
    return crc ^ 0xffffffff


def edit_leaf(path, logical, edit, node_size=16384):
    offsets = physical_offsets(path, logical)
    with path.open('r+b') as image:
        for offset in offsets:
            image.seek(offset)
            node = bytearray(image.read(node_size))
            assert len(node) == node_size and node[100] == 0
            assert struct.unpack_from('<I', node)[0] == crc32c(node[32:])
            edit(node)
            struct.pack_into('<I', node, 0, crc32c(node[32:]))
            image.seek(offset)
            image.write(node)


def split_overlapping_csums(node):
    # The small fixture has one checksum item. Split its data in place, but
    # start the second range one sector too early. Keep both leaf items sorted
    # and their payloads disjoint, so only their logical ranges overlap.
    assert struct.unpack_from('<I', node, 96) == (1,)
    obj, kind, logical, offset, size = struct.unpack_from('<QBQII', node, HEADER)
    assert obj == (1 << 64) - 10 and kind == 128 and size >= 12
    assert offset >= 50
    first_size = 8
    first = node[HEADER + offset:HEADER + offset + first_size]
    rest = node[HEADER + offset + first_size:HEADER + offset + size]
    node[HEADER + offset:] = rest + first
    struct.pack_into('<I', node, 96, 2)
    struct.pack_into('<QBQII', node, HEADER, obj, kind, logical, offset + len(rest), len(first))
    struct.pack_into('<QBQII', node, HEADER + 25, obj, kind, logical + SECTOR, offset, len(rest))


def prepare(tmp):
    root = tmp / 'root'
    sub = root / 'sub'
    sub.mkdir(parents=True)
    (root / 'hello.txt').write_bytes(b'inline btrfs fixture\n')
    # Enough small directory records/inodes to create a level-1 filesystem tree.
    for i in range(200):
        (sub / f'f{i:03}').touch()
    data = b''.join(f'extent sequence {i:06d}\n'.encode() for i in range(5400))
    (sub / 'big.txt').write_bytes(data)
    clean = tmp / 'clean.img'
    with clean.open('wb') as f:
        f.truncate(SIZE)
    sp.run(['mkfs.btrfs', '-q', '-s', '4096', '-n', '16384', '-d', 'single',
            '-m', 'dup', '-r', root, clean], check=True)
    check(clean)
    fs = sp.check_output(['btrfs', 'inspect-internal', 'dump-tree', '-t', 'fs', clean])
    assert re.search(rb'^node \d+ level [1-7] ', fs, re.M), fs[:500]
    extent = re.search(rb'extent data disk byte (\d+) nr \d+', fs)
    assert extent and int(extent[1]) != 0
    logical = int(extent[1])
    # Derive the physical location externally, rather than testing with our own reader.
    physical = physical_offsets(clean, logical)[0]
    bad_super = tmp / 'bad-super.img'
    bad_data = tmp / 'bad-data.img'
    bad_csum = tmp / 'bad-csum.img'
    for clone in (bad_super, bad_data, bad_csum):
        sp.run(['cp', '--sparse=always', clean, clone], check=True)
    corrupt(bad_super, SUPER)  # preserve detection signature, fail admission
    corrupt(bad_data, physical + 3 * SECTOR + 7)  # fail mid-stream
    check(bad_data, ok=False)
    tree = sp.check_output(['btrfs', 'inspect-internal', 'dump-tree', '-t', 'csum', clean])
    leaf = int(re.search(rb'^leaf (\d+) items 1 ', tree, re.M)[1])
    edit_leaf(bad_csum, leaf, split_overlapping_csums)

    # A nonzero partition offset catches accidental logical/physical or
    # 512-byte unit mixups. The bad fixtures can be raw superfloppies.
    partitioned = tmp / 'partitioned.img'
    with partitioned.open('wb') as f:
        f.truncate(SIZE + 1024 * 1024)
    sp.run(['sfdisk', '--quiet', partitioned], check=True,
           input=b'label: dos\nstart=2048, size=262144, type=83\n')
    sp.run(['dd', f'if={clean}', f'of={partitioned}', 'bs=1M', 'seek=1',
            'conv=notrunc,sparse', 'status=none'], check=True)
    fat = tmp / 'output.img'
    with fat.open('wb') as f:
        f.truncate(48 * 1024 * 1024)
    sp.run(['mkfs.fat', '-F', '32', fat], check=True, stdout=sp.DEVNULL)
    return clean, (partitioned, bad_super, bad_data, fat, bad_csum), data


def prepare_legacy(tmp):
    root = tmp / 'legacy'
    root.mkdir()
    for name in ('leading', 'trailing', 'prealloc'):
        (root / name).write_bytes(b'x' * SECTOR)
    (root / 'middle').write_bytes(b'y' * (1024 * 1024 + SECTOR))
    (root / 'good').write_bytes(b'legacy inline fixture\n')
    clean = tmp / 'legacy.img'
    with clean.open('wb') as image:
        image.truncate(SIZE)
    sp.run(['mkfs.btrfs', '-q', '-O', '^no-holes', '-s', str(SECTOR), '-n', '16384',
            '-d', 'single', '-m', 'dup', '-r', root, clean], check=True)
    check(clean)
    tree = sp.check_output(['btrfs', 'inspect-internal', 'dump-tree', '-t', 'fs', clean])
    leaf = int(re.search(rb'^leaf (\d+) items ', tree, re.M)[1])

    def sparse_items(node):
        # Resolve inode numbers through the root's DIR_INDEX entries.
        items = {}
        names = {}
        for i in range(struct.unpack_from('<I', node, 96)[0]):
            descriptor = HEADER + i * 25
            oid, kind, start, offset, length = struct.unpack_from('<QBQII', node, descriptor)
            payload = HEADER + offset
            items[oid, kind, start] = descriptor, payload
            if oid == 256 and kind == 96:
                target = struct.unpack_from('<Q', node, payload)[0]
                names[bytes(node[payload + 30:payload + length])] = target

        def size(name, value):
            struct.pack_into('<Q', node, items[names[name], 1, 0][1] + 16, value)

        def move(name, start, new_start):
            struct.pack_into('<Q', node, items[names[name], 108, start][0] + 9, new_start)

        size(b'leading', 2 * SECTOR)
        move(b'leading', 0, SECTOR)
        size(b'trailing', 2 * SECTOR)
        size(b'middle', 1024 * 1024 + 2 * SECTOR)
        move(b'middle', 1024 * 1024, 1024 * 1024 + SECTOR)
        size(b'prealloc', 0)
        node[items[names[b'prealloc'], 108, 0][1] + 20] = 2

    edit_leaf(clean, leaf, sparse_items)
    return clean


def prepare_subvolumes(tmp, data):
    source = tmp / 'fedora'
    nested = source / 'root' / 'etc' / 'nested'
    nested.mkdir(parents=True)
    (source / 'home').mkdir()
    (source / 'root' / 'etc' / 'release').write_bytes(b'root subvolume\n')
    (source / 'home' / 'release').write_bytes(b'home subvolume\n')
    (nested / 'big.txt').write_bytes(data)
    (source / 'top').write_bytes(b'top-level tree\n')
    fedora = tmp / 'fedora.img'
    with fedora.open('wb') as image:
        image.truncate(SIZE)
    sp.run(['mkfs.btrfs', '-q', '-s', str(SECTOR), '-n', '16384', '-d', 'single',
            '-m', 'dup', '-r', source, '--subvol', 'rw:root', '--subvol', 'ro:home',
            '--subvol', 'rw:root/etc/nested', fedora], check=True)
    check(fedora)
    roots = sp.check_output(['btrfs', 'inspect-internal', 'dump-tree', '-t', 'root', fedora])
    leaf = int(re.search(rb'^leaf (\d+) items ', roots, re.M)[1])
    broken = tmp / 'bad-subvol-ref.img'
    sp.run(['cp', '--sparse=always', fedora, broken], check=True)

    def change_backref(node):
        for i in range(struct.unpack_from('<I', node, 96)[0]):
            _, kind, parent, offset, size = struct.unpack_from('<QBQII', node, HEADER + i * 25)
            at = HEADER + offset
            if kind == 144 and parent == 5 and node[at + 18:at + size] == b'root':
                node[at + 18] = ord('x')
                return
        raise AssertionError('missing root subvolume backref')

    edit_leaf(broken, leaf, change_backref)
    return fedora, broken


def prepare_compressed(tmp, data):
    source = tmp / 'compressed'
    source.mkdir()
    (source / 'big.txt').write_bytes(data)
    path = tmp / 'compressed.img'
    with path.open('wb') as image:
        image.truncate(SIZE)
    sp.run(['mkfs.btrfs', '-q', '-s', str(SECTOR), '-r', source, '--compress', 'zstd', path],
           check=True)
    check(path)
    tree = sp.check_output(['btrfs', 'inspect-internal', 'dump-tree', '-t', 'fs', path])
    assert re.search(rb'compression 3\b', tree), tree
    return path


def guest(boot, disks, commands, log_name):
    log = BUILD / log_name
    log.write_bytes(b'')
    args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
            '-display', 'none', '-no-reboot', '-monitor', 'stdio', '-serial', f'file:{log}',
            '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
            '-drive', f'file={boot},format=raw,snapshot=on']
    for image in disks:
        args += ['-drive', f'file={image},format=raw']
    with sp.Popen(args, stdin=sp.PIPE, stdout=sp.DEVNULL) as vm:
        def monitor(text):
            vm.stdin.write(f'{text}\n'.encode())
            vm.stdin.flush()

        def wait(stage, start, markers, timeout):
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                out = log.read_bytes().replace(b'\r', b'')
                if vm.poll() is not None or b'PANIC' in out or b'FATAL' in out:
                    raise RuntimeError(f'{stage}: guest failed; see {log}')
                tail = out[start:]
                if all(marker in tail for marker in markers) and tail.endswith(PROMPT + b' '):
                    return
                time.sleep(0.1)
            raise RuntimeError(f'{stage}: timeout ({markers!r}); see {log}')

        def command(text, *markers):
            start = len(log.read_bytes().replace(b'\r', b''))
            aliases = {' ': 'spc', '/': 'slash', '.': 'dot', '-': 'minus'}
            for c in text:
                monitor(f'sendkey {aliases.get(c, c)} 30')
                time.sleep(0.065)
            monitor('sendkey ret 30')
            wait(text, start, markers, 30)

        try:
            wait('boot', 0, (), int(os.getenv('BOOT_READY_TIMEOUT', '90')))
            for args in commands:
                command(*args)
            monitor('quit')
            if vm.wait(timeout=10) != 0:
                raise RuntimeError('QEMU quit failed')
        finally:
            if vm.poll() is None:
                vm.kill()


def main():
    with tempfile.TemporaryDirectory(prefix='btrfs-test-', dir=BUILD) as d:
        boot = Path(d) / 'boot.img'
        sp.run(['cp', '--sparse=always', BUILD / 'hdd.img', boot], check=True)
        clean, disks, data = prepare(Path(d))
        (partitioned, bad_super, bad_data, fat, bad_csum) = disks
        legacy = prepare_legacy(Path(d))
        mkfs_help = sp.run(['mkfs.btrfs', '--help'], stdout=sp.PIPE, stderr=sp.STDOUT).stdout
        subvolumes = prepare_subvolumes(Path(d), data) if b'--subvol' in mkfs_help else ()
        compressed = (prepare_compressed(Path(d), data),) if b'--compress' in mkfs_help else ()
        read_only = (partitioned, bad_super, bad_data, bad_csum, legacy, *subvolumes, *compressed)
        before = list(map(digest, read_only))
        guest(boot, disks, [
            ('mount /mnt auto sdb1 rw', b'FAILED: Read-only file system'),
            ('mount /bad btrfs sdc', b'FAILED: I/O error'),
            ('mount /mnt auto sdb1', b'OK (btrfs, ro)'),
            ('ls /mnt/sub', b'f199', b'big.txt'),
            ('cat /mnt/hello.txt', b'\ninline btrfs fixture\n'),
            ('touch /mnt/no.txt', b'Read-only file system'),
            ('mount /dst fat32 sde rw', b'OK (fat32, rw)'),
            ('cp /mnt/sub/big.txt /dst/big.txt', b'Copied:'),
            ('mount /damaged btrfs sdd', b'OK (btrfs, ro)'),
            ('cp /damaged/sub/big.txt /dst/bad.txt', b'I/O error'),
            ('mount /overlap btrfs sdf', b'FAILED: I/O error'),
            ('sync', b'sync: done'),
            ('umount /dst', b'/dst'),
        ], 'qemu-btrfs-test.log')
        guest(boot, (legacy,), [
            ('mount /mnt btrfs sdb', b'OK (btrfs, ro)'),
            ('cat /mnt/good', b'\nlegacy inline fixture\n'),
            ('cat /mnt/leading', b'cat: /mnt/leading: I/O error'),
            ('cat /mnt/middle', b'cat: /mnt/middle: I/O error'),
            ('cat /mnt/trailing', b'cat: /mnt/trailing: I/O error'),
            ('cat /mnt/prealloc', b'cat: /mnt/prealloc: Operation not supported'),
        ], 'qemu-btrfs-legacy-test.log')
        if subvolumes:
            guest(boot, (*subvolumes, fat), [
                ('mount /mnt auto sdb', b'OK (btrfs, ro)'),
                ('ls /mnt', b'home', b'root', b'top'),
                ('ls /mnt/root/etc', b'nested', b'release'),
                ('cat /mnt/top', b'\ntop-level tree\n'),
                ('cat /mnt/root/etc/release', b'\nroot subvolume\n'),
                ('cat /mnt/home/release', b'\nhome subvolume\n'),
                ('touch /mnt/home/new', b'Read-only file system'),
                ('mount /dst fat32 sdd rw', b'OK (fat32, rw)'),
                ('cp /mnt/root/etc/nested/big.txt /dst/nested.txt', b'Copied:'),
                ('mount /bad btrfs sdc', b'OK (btrfs, ro)'),
                ('cat /bad/root/etc/release', b'cat: /bad/root/etc/release: I/O error'),
                ('cat /bad/home/release', b'\nhome subvolume\n'),
                ('sync', b'sync: done'),
                ('umount /dst', b'/dst'),
            ], 'qemu-btrfs-subvol-test.log')
            assert sp.check_output(['mtype', '-i', fat, '::nested.txt']) == data
        else:
            print('SKIP Btrfs subvolumes: mkfs.btrfs lacks --subvol')
        if compressed:
            guest(boot, compressed, [
                ('mount /mnt btrfs sdb', b'OK (btrfs, ro)'),
                ('ls /mnt', b'big.txt'),
                ('cat /mnt/big.txt', b'cat: /mnt/big.txt: Operation not supported'),
            ], 'qemu-btrfs-compressed-test.log')
        else:
            print('SKIP Btrfs compression: mkfs.btrfs lacks --compress')
        assert before == list(map(digest, read_only)), 'Btrfs input changed'
        check(clean)
        sp.run(['fsck.fat', '-n', fat], check=True)
        assert sp.check_output(['mtype', '-i', fat, '::big.txt']) == data
        assert sp.run(['mdir', '-i', fat, '::bad.txt'], capture_output=True).returncode != 0
    print('PASS Btrfs: partition detection, tree reads, checksum rejection, RO, byte-exact copy and external checks')


if __name__ == '__main__':
    os.chdir(Path(__file__).resolve().parents[1])
    main()
