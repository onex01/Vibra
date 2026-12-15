#!/usr/bin/env python3
"""После make build: проверить, что загрузка и sync не меняют FAT32-диски."""

import filecmp
import os
import re
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path


BUILD = Path('build')
QEMU = os.getenv('QEMU', 'qemu-system-x86_64')
READY = int(os.getenv('BOOT_READY_TIMEOUT', '90'))
TIMEOUT = int(os.getenv('FOREIGN_DISK_TEST_TIMEOUT', '150'))  # на загрузку
PROMPT = b'vibra:/>'
CASES = {
    'markers': ['FOREIGNESP', 'FOREIGNELF'],
    'default': ['VIBRALOG'],
    'ambiguous': ['VIBRALOG', 'VIBRALOG'],
    'damaged-fat': ['VIBRALOG'],
}
REFUSALS = {
    'ambiguous': b'ambiguous VIBRALOG volumes',
    'damaged-fat': b'cannot validate VIBRALOG cluster ownership (I/O or inconsistent FAT)',
}


def prepare(directory, case, labels):
    boot = directory / 'boot.img'
    sp.run(['cp', '--sparse=always', BUILD / 'hdd.img', boot], check=True)
    if case in REFUSALS:
        conf = '::/limine/limine.conf'
        data = sp.check_output(['mtype', '-i', boot, conf])
        # В образе make setup одна запись. Не передаём log= дважды, даже
        # если в имеющемся hdd.img уже указан cmdline: log=ram.
        data = re.sub(rb'(?im)^[ \t]*cmdline:.*$', b'', data)
        sp.run(['mcopy', '-o', '-i', boot, '-', conf], check=True,
               input=data.rstrip() + b'\n    cmdline: log=vibralog\n')

    disks = []
    for index, label in enumerate(labels):
        disk = directory / f'{index}-{label}.img'
        with disk.open('xb') as f:
            f.truncate(48 * 1024 * 1024)
        sp.run(['mkfs.fat', '-F', '32', '-n', label, disk], check=True)
        if label == 'FOREIGNESP':
            sp.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT'], check=True)
            marker = '::/EFI/BOOT/BOOTX64.EFI'
        elif label == 'FOREIGNELF':
            marker = '::/KERNEL.ELF'
        else:
            marker = '::/KEEP.TXT'
        sp.run(['mcopy', '-i', disk, '-', marker], input=disk.name.encode(), check=True)
        if case == 'damaged-fat':
            # Keep BPB and primary FAT readable. In the mirror only, mark
            # the root's cluster free, so ownership cannot be established.
            with disk.open('r+b') as image:
                bpb = image.read(512)
                bps = int.from_bytes(bpb[11:13], 'little')
                reserved = int.from_bytes(bpb[14:16], 'little')
                fat_size = int.from_bytes(bpb[36:40], 'little')
                root = int.from_bytes(bpb[44:48], 'little')
                if bpb[16] != 2 or not (bps and reserved and fat_size and root >= 2):
                    raise RuntimeError('invalid FAT32 fixture geometry')
                image.seek((reserved + fat_size) * bps + root * 4)
                image.write(b'\0' * 4)
        disks.append(disk)

    # Загрузочный диск тоже кандидат. Эталон снимаем уже после правки Limine.
    disks.append(boot)
    for disk in disks:
        sp.run(['cp', '--sparse=always', disk, disk.with_suffix('.before')], check=True)
    return disks


def boot_guest(disks, serial, debug, stderr, refused):
    args = [QEMU, '-M', 'q35', '-m', '256M', '-nodefaults', '-device', 'VGA',
            '-display', 'none', '-no-reboot',
            '-monitor', 'stdio', '-serial', f'file:{serial}', '-debugcon', f'file:{debug}',
            '-global', 'isa-debugcon.iobase=0xe9',
            '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on']
    # Чужой ESP раньше настоящего в порядке обхода AHCI. Все диски доступны
    # для записи без snapshot, иначе QEMU скроет изменения от сравнения.
    for i, disk in enumerate(disks):
        order = ',bootindex=1' if disk == disks[-1] else ''
        args += ['-drive', f'if=none,id=d{i},format=raw,file={disk}',
                 '-device', f'ide-hd,bus=ide.{i},drive=d{i}{order}']

    deadline = time.monotonic() + TIMEOUT

    def wait_for(stage, ready, limit=deadline):
        while time.monotonic() < limit:
            if proc.poll() is not None:
                raise RuntimeError(f'{stage}: QEMU exited early ({proc.returncode})')
            output = serial.read_bytes()
            if b'PANIC' in output or b'FATAL' in output or b'[HALT]' in debug.read_bytes():
                raise RuntimeError(f'{stage}: kernel failure')
            if ready(output):
                return output
            time.sleep(0.1)
        raise RuntimeError(f'timeout: {stage}')

    def command(text, marker):
        start = serial.stat().st_size
        for key in [*text, 'ret']:
            proc.stdin.write(f'sendkey {key} 30\n'.encode())
            time.sleep(0.08)
        # Ответ и следующее приглашение только в новой части serial.
        return wait_for(text, lambda s: PROMPT in s[start:].partition(marker)[2])[start:]

    serial.touch()
    debug.touch()
    with stderr.open('wb') as errors, sp.Popen(
        args, stdin=sp.PIPE, bufsize=0, stdout=sp.DEVNULL, stderr=errors
    ) as proc:
        try:
            wait_for('shell', lambda s: PROMPT in s.partition(b'[BOOT] Step 9: Filesystem')[2],
                     min(deadline, time.monotonic() + READY))
            # 3 × 5 с гостевого времени: пройти старый порог повторного attach (10 с).
            wait_for('idle', lambda _: debug.read_bytes().count(b'[HEARTBEAT]') >= 3)
            listing = command('disks', b'I/O: read ')
            command('sync', b'sync: completed with errors' if refused else b'sync: done')
            if refused:
                command('quit', b'Shutdown cancelled.')
            proc.stdin.write(b'quit\n')
            if proc.wait(timeout=10) != 0:
                raise RuntimeError(f'QEMU exit status {proc.returncode}')
            return listing
        finally:
            if proc.poll() is None:
                proc.kill()


def run_case(case, labels, logs):
    serial, debug, stderr = logs
    with tempfile.TemporaryDirectory(dir=BUILD) as tmp:
        disks = prepare(Path(tmp), case, labels)
        listing = boot_guest(disks, serial, debug, stderr, case in REFUSALS)
        changed = [d.name for d in disks
                   if not filecmp.cmp(d, d.with_suffix('.before'), shallow=False)]
        if changed:
            raise RuntimeError(f'changed disks: {changed}')

    rows = re.findall(rb'(?m)^(sd[a-z]) +disk +\d+ MiB +0 +fat32 +(\w+) *\r?$', listing)
    expected = sorted(labels + ['VIBRA'])
    if len(dict(rows)) != len(expected) or sorted(label.decode() for _, label in rows) != expected:
        raise RuntimeError(f'expected FAT32 disks {expected}, got {rows}')
    output = serial.read_bytes()
    if re.search(rb'PANIC|FATAL|\[LOG\] writing logs to', output) or b'[HALT]' in debug.read_bytes():
        raise RuntimeError('kernel failure or unexpected disk log sink')
    if case in REFUSALS and REFUSALS[case] not in output:
        raise RuntimeError(f'missing VIBRALOG refusal diagnostic {REFUSALS[case]!r}')


def main():
    os.chdir(Path(__file__).resolve().parent.parent)
    if not (BUILD / 'hdd.img').is_file() or not Path('OVMF.fd').is_file():
        sys.exit('run make setup && make build first')
    logs = {case: [BUILD / f'qemu-foreign-disk-{case}-{kind}.log'
                   for kind in ('serial', 'debugcon', 'stderr')] for case in CASES}
    for paths in logs.values():
        for path in paths:
            path.unlink(missing_ok=True)
    with (BUILD / 'foreign-disk-test-status.txt').open('w') as report:
        for case, labels in CASES.items():
            print(f'==> foreign-disk-test: {case}', flush=True)
            try:
                run_case(case, labels, logs[case])
            except (OSError, RuntimeError, sp.SubprocessError) as error:
                print(f'[FAIL] {case}: {error}', file=report)
                for path in logs[case]:
                    if path.exists():
                        print(f'--- {path} ---', file=sys.stderr)
                        print(path.read_bytes()[-3000:].decode(errors='replace'), file=sys.stderr)
                sys.exit(f'{case}: {error}')
            print(f'[ OK ] {case}: all disks unchanged', file=report, flush=True)
    print('foreign-disk-test passed')


if __name__ == '__main__':
    main()
