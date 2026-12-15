#!/usr/bin/env python3
"""Hold an NVMe read past the guest deadline, then deliver its completion."""

import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import time


def main():
    os.chdir(Path(__file__).resolve().parent.parent)
    build = Path('build')
    serial = build / 'qemu-nvme-timeout.log'
    monitor = build / 'qemu-nvme-timeout-monitor.log'
    serial.write_bytes(b'')
    prompt = b'vibra:/>'
    timeout = b'[NVMe] I/O command timed out (opcode=0x2)'
    deadline = time.monotonic() + int(os.getenv('NVME_TIMEOUT_TEST_TIMEOUT', '120'))

    with tempfile.TemporaryDirectory(dir=build) as tmp:
        boot = Path(tmp) / 'boot.img'
        shutil.copyfile(build / 'hdd.img', boot)
        disk = Path(tmp) / 'nvme.img'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        sp.run(['mkfs.fat', '-F', '32', '-n', 'NVMETIMEOUT', disk], check=True)
        sp.run(['mcopy', '-i', disk, '-', '::/KEEP.TXT'], input=b'nvme canary\n', check=True)
        args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
                '-display', 'none', '-no-reboot', '-monitor', 'stdio',
                '-serial', f'file:{serial}',
                '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
                '-drive', f'file={boot},format=raw,snapshot=on',
                '-drive', f'if=none,id=nvme-test,format=raw,file=blkdebug::{disk}',
                '-device', 'nvme,drive=nvme-test,serial=TIMEOUTTEST']
        with monitor.open('wb') as output, sp.Popen(
            args, stdin=sp.PIPE, stdout=output, stderr=sp.STDOUT, bufsize=0
        ) as guest:
            def send(text):
                guest.stdin.write(f'{text}\n'.encode())

            def wait_for(marker, start=0, next_prompt=False):
                while time.monotonic() < deadline and guest.poll() is None:
                    log = serial.read_bytes()
                    if b'KERNEL PANIC' in log or b'[FATAL]' in log:
                        break
                    _, found, tail = log[start:].partition(marker)
                    if found and (not next_prompt or prompt in tail):
                        return
                    time.sleep(0.05)
                raise RuntimeError(f'Missing {marker!r}; see {serial} and {monitor}')

            def command(text, marker):
                start = serial.stat().st_size
                keys = {' ': 'spc', '/': 'slash', '.': 'dot', '-': 'minus'}
                for key in [*(keys.get(ch, ch) for ch in text), 'ret']:
                    send(f'sendkey {key} 30')
                    time.sleep(0.07)
                wait_for(marker, start, next_prompt=True)

            try:
                wait_for(prompt)
                command('mount /dev/sdb /mnt ro', b'OK (fat32, ro)')
                command('cat /mnt/keep.txt', b'nvme canary')
                send('qemu-io nvme-test "break read_aio late-read"')
                command('cat /mnt/keep.txt', timeout)
                send('qemu-io nvme-test "resume late-read"')
                command('cat /mnt/keep.txt', b'cat: /mnt/keep.txt: I/O error')
                command('diag heap-check', b'OK: all free-list headers valid')
                send('quit')
                if guest.wait(timeout=10) != 0:
                    raise RuntimeError(f'QEMU failed; see {monitor}')
                if serial.read_bytes().count(timeout) != 1 or b'Could not resume' in monitor.read_bytes():
                    raise RuntimeError(f'Late completion test failed; see {serial} and {monitor}')
            finally:
                if guest.poll() is None:
                    guest.kill()

    print('PASS: NVMe timeout, late read completion and retired queue')


if __name__ == '__main__':
    main()
