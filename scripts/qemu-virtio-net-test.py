#!/usr/bin/env python3
"""Virtio legacy Ethernet traffic and modern-only refusal on temporary disks."""
import argparse
import hashlib
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def modern_refused():
    with tempfile.TemporaryDirectory(prefix='vibra-virtio-modern-') as tmp:
        disk, log = Path(tmp) / 'fat.img', Path(tmp) / 'serial.log'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for src, dst in [('limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                         ('limine.conf', 'limine/limine.conf'),
                         ('target/x86_64-unknown-none/release/vibra', 'kernel.elf')]:
            subprocess.run(['mcopy', '-i', disk, ROOT / src, '::/' + dst], check=True)
        before = hashlib.sha256(disk.read_bytes()).digest()
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-display', 'none', '-serial', 'stdio', '-monitor', 'none', '-no-reboot',
                '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev', 'user,id=n',
                '-device', 'virtio-net-pci,disable-legacy=on,netdev=n']
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            def wait_for(marker, pos=0):
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline and guest.poll() is None:
                    data = log.read_bytes()[pos:]
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    if marker in data:
                        return
                    time.sleep(0.1)
                raise RuntimeError(f'modern-only missing {marker!r}')
            try:
                wait_for(b'vibra:/>')
                data = log.read_bytes()
                assert b'[NET] supported Ethernet controller not found; network not initialized' in data
                assert b'[virtio-net] RX/TX ready' not in data
                pos = log.stat().st_size
                for byte in b'diag net\r':
                    guest.stdin.write(bytes([byte]))
                    guest.stdin.flush()
                    time.sleep(0.03)
                wait_for(b'virtio-net legacy inactive', pos)
                wait_for(b'vibra:/>', pos)
            except Exception:
                print(log.read_text(errors='replace')[-4500:])
                raise
            finally:
                guest.terminate()
                guest.wait(timeout=10)
        assert hashlib.sha256(disk.read_bytes()).digest() == before
        subprocess.run(['fsck.fat', '-n', disk], check=True, stdout=subprocess.DEVNULL)
        print('virtio-net modern-only refused, console responsive, disk unchanged OK', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--modern-only', action='store_true')
    args = parser.parse_args()
    if not args.modern_only:
        runpy.run_path(str(ROOT / 'scripts/qemu-http-test.py'))['verify']('virtio-net-pci,disable-modern=on')
        runpy.run_path(str(ROOT / 'scripts/qemu-ssh-test.py'))['verify']('virtio-net-pci,disable-modern=on')
    modern_refused()
