"""Run after make build. Use an isolated QEMU snapshot and a loopback peer."""
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def verify(nic):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as peer, tempfile.TemporaryDirectory() as tmp:
        peer.bind(('127.0.0.1', 0))
        peer.settimeout(8)
        log = Path(tmp) / 'serial.log'
        cmd = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
               '-display', 'none', '-monitor', 'stdio', '-serial', f'file:{log}', '-no-reboot',
               '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
               '-drive', f'file={ROOT}/build/hdd.img,format=raw,snapshot=on',
               '-netdev', 'user,id=n0', '-device', f'{nic},netdev=n0']
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                              env=dict(os.environ, TMPDIR=tmp)) as proc:
            def wait_for(marker, seconds):
                limit = time.monotonic() + seconds
                while time.monotonic() < limit and proc.poll() is None:
                    if log.exists() and marker in log.read_bytes():
                        return
                    time.sleep(0.1)
                raise RuntimeError(f'{nic} missing {marker!r}')

            try:
                wait_for(b'vibra:/>', 40)
                time.sleep(1)
                command = f'udpecho 10.0.2.2 {peer.getsockname()[1]} vibra'
                for char in [*command, 'ret']:
                    key = {' ': 'spc', '.': 'dot'}.get(char, char)
                    proc.stdin.write(f'sendkey {key} 40'.encode() + bytes([10]))
                    proc.stdin.flush()
                    time.sleep(0.09)
                payload, addr = peer.recvfrom(2048)
                if payload != b'vibra':
                    raise RuntimeError(f'unexpected payload {payload!r}')
                peer.sendto(payload, addr)
                wait_for(b'UDP echo OK 5 bytes', 6)
                print(nic, 'UDP echo OK', flush=True)
            except Exception:
                if log.exists():
                    print(log.read_text(errors='replace')[-1500:])
                raise
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        proc.kill()


if __name__ == '__main__':
    for adapter in ('e1000', 'rtl8139'):
        verify(adapter)
