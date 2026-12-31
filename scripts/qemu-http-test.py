"""HTTP download over user networking to an isolated FAT32 disk."""
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
BODY = bytes(range(256)) * 389 + b'end'


def verify(nic):
    with socket.socket() as server, tempfile.TemporaryDirectory() as tmp:
        server.bind(('127.0.0.1', 0))
        server.listen(1)
        server.settimeout(12)
        port = server.getsockname()[1]
        disk = Path(tmp) / 'fat.img'
        log = Path(tmp) / 'serial.log'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for src, dst in [('limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                         ('limine.conf', 'limine/limine.conf'),
                         ('target/x86_64-unknown-none/release/vibra', 'kernel.elf')]:
            subprocess.run(['mcopy', '-i', disk, ROOT / src, '::/' + dst], check=True)
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-display', 'none', '-monitor', 'none', '-serial', 'stdio', '-no-reboot',
                '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev', 'user,id=n,dhcpstart=10.0.2.31', '-device', f'{nic},netdev=n']
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            def wait_for(marker, pos=0, seconds=30):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline and guest.poll() is None:
                    data = log.read_bytes()[pos:]
                    if marker in data:
                        return
                    if b'KERNEL PANIC' in data or b'wget failed' in data:
                        break
                    time.sleep(0.1)
                raise RuntimeError(f'{nic} missing {marker!r}')

            def send(text):
                pos = log.stat().st_size
                for c in (text + '\r').encode():
                    guest.stdin.write(bytes([c]))
                    guest.stdin.flush()
                    time.sleep(0.03)
                return pos

            try:
                wait_for(b'vibra:/>', seconds=50)
                time.sleep(0.5)
                wait_for(b'DHCP bound 10.0.2.31 ', send('dhcp'))
                wait_for(b'DHCP renewed 10.0.2.31 ', send('dhcp renew'))
                wait_for(b'PING sent=1 received=1 lost=0', send('ping 10.0.2.2 1'))
                wait_for(b'OK (fat32, rw)', send('mount /dst fat32 sda rw'))
                for path, body, marker in [('short', BODY[:2000], b'HTTP error Length'),
                                           ('good', BODY, f'HTTP saved {len(BODY)} bytes'.encode())]:
                    pos = send(f'wget http://10.0.2.2:{port}/{path} /dst/test.bin')
                    with server.accept()[0] as client:
                        client.settimeout(10)
                        with client.makefile('rb') as stream:
                            request = stream.readline()
                            assert stream.readline() == f'Host: 10.0.2.2:{port}\r\n'.encode()
                            assert stream.readline() == b'Connection: close\r\n'
                            assert stream.readline() == b'\r\n'
                        assert request == f'GET /{path} HTTP/1.0\r\n'.encode(), request
                        client.sendall(f'HTTP/1.0 200 OK\r\nContent-Length: {len(BODY)}\r\n'.encode())
                        time.sleep(0.1)
                        client.sendall(b'\r\n' + body)
                        client.shutdown(socket.SHUT_WR)
                    wait_for(marker, pos)
                wait_for(b'wget failed: File already exists', send(f'wget http://10.0.2.2:{port}/again /dst/test.bin'))
                wait_for(b'Unmounted /dst', send('umount /dst'))
            except Exception:
                print(log.read_text(errors='replace')[-2200:])
                raise
            finally:
                guest.terminate()
                guest.wait(timeout=10)
        subprocess.run(['fsck.fat', '-n', disk], check=True)
        assert subprocess.check_output(['mtype', '-i', disk, '::/TEST.BIN']) == BODY
        print(nic, 'DHCP acquire/renew, ping, truncated HTTP, download and overwrite checks OK', flush=True)


if __name__ == '__main__':
    for adapter in ('e1000', 'rtl8139'):
        verify(adapter)
