#!/usr/bin/env python3
"""Exercise foreground SSH with PS/2 input and a framebuffer, without COM1."""
import hashlib
import importlib.util
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').digest()


def verify():
    spec = importlib.util.spec_from_file_location('ssh_fixture', ROOT / 'scripts/qemu-ssh-test.py')
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)
    screenshot = ROOT / 'build/ssh-noserial.ppm'
    prompt_screen = ROOT / 'build/ssh-noserial-prompt.ppm'
    screenshot.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='vibra-ssh-noserial-') as tmp:
        temp = Path(tmp)
        for name in ('host', 'client', 'other'):
            subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '',
                            '-f', str(temp / name)], check=True)
        (temp / 'host.seed').write_bytes(fixture.host_seed(temp / 'host'))
        with socket.socket() as reserve:
            reserve.bind(('127.0.0.1', 0))
            port = reserve.getsockname()[1]
        public = (temp / 'host.pub').read_text().split()
        known = temp / 'known_hosts'
        known.write_text(f'[127.0.0.1]:{port} {public[0]} {public[1]}\n')
        disk, trace = temp / 'fat.img', temp / 'debugcon.log'
        trace.write_bytes(b'')
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for src, dst in [(ROOT / 'limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                         (ROOT / 'limine.conf', 'limine/limine.conf'),
                         (ROOT / 'target/x86_64-unknown-none/release/vibra', 'kernel.elf'),
                         (temp / 'host.seed', 'host.seed'),
                         (temp / 'client.pub', 'client.pub')]:
            subprocess.run(['mcopy', '-i', disk, src, '::/' + dst], check=True)
        before = digest(disk)
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-cpu', 'max', '-display', 'none', '-serial', 'none', '-monitor', 'stdio',
                '-debugcon', f'file:{trace}', '-global', 'isa-debugcon.iobase=0xe9',
                '-no-reboot', '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev',
                f'user,id=n,hostfwd=tcp:127.0.0.1:{port}-:22', '-device', 'e1000,netdev=n']
        with (temp / 'monitor.log').open('wb') as monitor_log, subprocess.Popen(
                argv, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                stderr=monitor_log, bufsize=0) as guest:
            def wait(marker, offset=0, seconds=60):
                deadline = time.monotonic() + seconds
                while guest.poll() is None and time.monotonic() < deadline:
                    data = trace.read_bytes()[offset:]
                    if marker in data:
                        return
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    time.sleep(0.1)
                raise RuntimeError(f'missing {marker!r}, debugcon tail {trace.read_bytes()[-1000:]!r}')

            def monitor(command):
                guest.stdin.write((command + '\n').encode())
                guest.stdin.flush()

            def send(command):
                offset = trace.stat().st_size
                keys = {' ': 'spc', '/': 'slash', '.': 'dot', '-': 'minus', '\n': 'ret'}
                for char in command + '\n':
                    monitor(f'sendkey {keys.get(char, char)} 35')
                    time.sleep(0.08)
                return offset

            def capture(path):
                path.unlink(missing_ok=True)
                monitor(f'screendump "{path}"')
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    if path.exists() and path.stat().st_size > 100_000:
                        parts = path.read_bytes().split(b'\n', 3)
                        if len(parts) == 4 and parts[0] == b'P6' and parts[2] == b'255':
                            width, height = map(int, parts[1].split())
                            if width > 0 and height > 0 and len(parts[3]) == width * height * 3:
                                return
                    if guest.poll() is not None:
                        break
                    time.sleep(0.1)
                raise RuntimeError(f'framebuffer screenshot missing {path}')

            def ssh(key='client', success=True):
                result = subprocess.run(['ssh', '-F', '/dev/null', '-T', '-p', str(port),
                    '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes',
                    '-o', 'StrictHostKeyChecking=yes', '-o', f'UserKnownHostsFile={known}',
                    '-o', 'GlobalKnownHostsFile=/dev/null', '-o', 'ConnectTimeout=12',
                    '-o', 'ConnectionAttempts=1', '-i', str(temp / key),
                    'vibra@127.0.0.1', 'version'], stdin=subprocess.DEVNULL,
                    capture_output=True, timeout=40, env={**os.environ, 'LC_ALL': 'C'})
                if success:
                    assert result.returncode == 0, (result.returncode, result.stderr)
                    assert b'Vibra' in result.stdout, result.stdout
                else:
                    assert result.returncode != 0 and b'Permission denied' in result.stderr, result.stderr
                time.sleep(0.3)

            try:
                wait(b'[BOOT] shell ready')
                wait(b'[CUR] draw col=9 ')
                offset = send('mount /keys fat32 sda ro')
                wait(b'[CUR] draw col=9 ', offset)
                send('sshd /keys/host.seed /keys/client.pub')
                ssh()
                # The public host key and startup status must be visible here.
                # The saved framebuffer is intended for visual inspection.
                capture(screenshot)
                ssh(key='other', success=False)
                ssh()
                offset = trace.stat().st_size
                monitor('sendkey ctrl-c 35')
                wait(b'[CUR] draw col=9 ', offset)
                offset = send('version')
                wait(b'[CUR] draw col=9 ', offset)
                capture(prompt_screen)
                send('reboot')
                assert guest.wait(timeout=20) == 0, 'abnormal guest reboot'
            except Exception:
                print(trace.read_text(errors='replace')[-5000:])
                print((temp / 'monitor.log').read_text(errors='replace')[-1000:])
                raise
            finally:
                if guest.poll() is None:
                    guest.terminate()
                    guest.wait(timeout=10)
        assert digest(disk) == before, 'SSH without COM1 changed the guest disk'
        subprocess.run(['fsck.fat', '-n', disk], check=True, stdout=subprocess.DEVNULL)
        print('PASS SSH without COM1, PS/2, pinned host key, wrong key rejection, recovery, '
              'Ctrl+C, framebuffer screenshots and unchanged disk', flush=True)
        print(screenshot)
        print(prompt_screen)


if __name__ == '__main__':
    verify()
