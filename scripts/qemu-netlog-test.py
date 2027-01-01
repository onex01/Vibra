#!/usr/bin/env python3
"""Verify opt-in UDP log export through QEMU with an unchanged temporary disk."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
MESSAGE = re.compile(rb'<134>1 - vibra kernel - LOG - run=([0-9a-f]{16}) '
                     rb'stream=(boot|shell) offset=([0-9]+) lost=([0-9]+) hex=([0-9a-f]+)')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').digest()


def verify(nic):
    with tempfile.TemporaryDirectory(prefix='vibra-netlog-') as tmp, socket.socket(
            socket.AF_INET, socket.SOCK_DGRAM) as peer:
        temp = Path(tmp)
        peer.bind(('127.0.0.1', 0))
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024 * 1024)
        peer.setblocking(False)
        port = peer.getsockname()[1]
        disk, log = temp / 'fat.img', temp / 'serial.log'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for src, dst in [(ROOT / 'limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                         (ROOT / 'limine.conf', 'limine/limine.conf'),
                         (ROOT / 'target/x86_64-unknown-none/release/vibra', 'kernel.elf')]:
            subprocess.run(['mcopy', '-i', disk, src, '::/' + dst], check=True)
        before = digest(disk)
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-cpu', 'max', '-display', 'none', '-monitor', 'none', '-serial', 'stdio',
                '-no-reboot', '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev', 'user,id=n',
                '-device', f'{nic},netdev=n']
        streams, ends, records = {}, {}, []
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            def pump():
                while True:
                    try:
                        payload, _ = peer.recvfrom(2048)
                    except BlockingIOError:
                        return
                    match = MESSAGE.fullmatch(payload)
                    assert match, f'invalid syslog datagram {payload!r}'
                    run, stream = int(match[1], 16), match[2].decode()
                    offset, lost = int(match[3]), int(match[4])
                    assert len(match[5]) % 2 == 0, 'odd hex payload length'
                    raw = bytes.fromhex(match[5].decode())
                    assert 0 < len(raw) <= 192, 'unbounded or empty log chunk'
                    key = run, stream
                    if key in ends:
                        assert offset == ends[key] + lost, (key, offset, ends[key], lost)
                    else:
                        assert offset == 0 and lost == 0, (key, offset, lost)
                    assert lost == 0, 'small local test unexpectedly overwrote the RAM log'
                    ends[key] = offset + len(raw)
                    streams.setdefault(key, bytearray()).extend(raw)
                    records.append((run, stream, offset, raw))

            def wait(marker, offset=0, seconds=60):
                deadline = time.monotonic() + seconds
                while guest.poll() is None and time.monotonic() < deadline:
                    pump()
                    data = log.read_bytes()[offset:]
                    if marker in data:
                        return data
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    time.sleep(0.05)
                raise RuntimeError(f'{nic} missing {marker!r}')

            def send(command):
                offset = log.stat().st_size
                for value in (command + '\r').encode():
                    guest.stdin.write(bytes([value]))
                    guest.stdin.flush()
                    pump()
                    time.sleep(0.025)
                return offset

            def command(text, marker):
                offset = send(text)
                wait(marker, offset)
                wait(b'vibra:/>', offset)
                return offset

            def received(predicate, seconds=30):
                deadline = time.monotonic() + seconds
                while guest.poll() is None and time.monotonic() < deadline:
                    pump()
                    if predicate():
                        return
                    time.sleep(0.02)
                raise RuntimeError(f'{nic} did not receive expected exported log bytes')

            def quiet(seconds):
                before_count = len(records)
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline:
                    pump()
                    assert len(records) == before_count, 'logger transmitted while disabled'
                    time.sleep(0.02)

            try:
                wait(b'vibra:/>')
                if nic == 'e1000e':
                    command('ifconfig up', b'Intel PCIe enabled')
                    command('dhcp', b'DHCP bound')
                command('netlog status', b'Network log disabled')
                retained = b'netlog-retained-marker'
                command(retained.decode(), b'Unknown command')
                invalid = ['0.0.0.0', '127.0.0.1', '224.0.0.1', '255.255.255.255', '10.0.2.15', '10.0.2.255']
                for address in invalid:
                    command(f'netlog on {address} {port}', b'Network log refused InvalidDestination')
                command('netlog on 10.0.2.2 0', b'Network log refused InvalidDestination')
                command('netlog on invalid 5514', b'Invalid IPv4 address or UDP port')
                quiet(0.3)
                command(f'netlog on 10.0.2.2 {port}', b'Network log enabled, retained')
                received(lambda: any(retained in data for (run, stream), data in streams.items()
                                     if stream == 'shell'))
                first_run = next(run for run, stream in streams if stream == 'shell')
                received(lambda: b'[BOOT]' in streams.get((first_run, 'boot'), b''))
                command(f'netlog on 10.0.2.2 {port}', b'Network log refused AlreadyRunning')
                live = b'netlog-live-marker'
                command(live.decode(), b'Unknown command')
                received(lambda: live in streams.get((first_run, 'shell'), b''))
                command('netlog flush', b'Network log submitted through current cursors')
                command('netlog status', f'destination=10.0.2.2 port={port} run={first_run:016x}'.encode())
                command('netlog off', b'Network log disabled')
                # Drain datagrams already submitted before off, then check silence.
                settle = time.monotonic() + 0.3
                while time.monotonic() < settle:
                    pump()
                    time.sleep(0.02)
                quiet(0.3)
                disabled = b'netlog-disabled-marker'
                command(disabled.decode(), b'Unknown command')
                quiet(1.2)
                command(f'netlog on 10.0.2.2 {port}', b'Network log enabled, retained')
                received(lambda: any(run != first_run and stream == 'shell' and disabled in data
                                     for (run, stream), data in streams.items()))
                second_run = next(run for run, stream in streams if run != first_run)
                assert second_run != first_run
                received(lambda: b'[BOOT]' in streams.get((second_run, 'boot'), b''))
                command('netlog off', b'Network log disabled')
                command('netlog status', b'Network log disabled')
                # An unreachable same-subnet target must leave the prompt responsive.
                command(f'netlog on 10.0.2.254 {port}', b'Network log enabled, retained')
                time.sleep(1.2)
                started = time.monotonic()
                command('version', b'Vibra')
                assert time.monotonic()-started < 6, 'unreachable logger stalled console'
                command('netlog off', b'Network log disabled')
                send('reboot')
                assert guest.wait(timeout=20) == 0, 'abnormal guest reboot'
            except Exception:
                print(log.read_text(errors='replace')[-7000:])
                print('records', len(records), 'streams', {key: len(data) for key, data in streams.items()})
                raise
            finally:
                if guest.poll() is None:
                    guest.terminate()
                    guest.wait(timeout=10)
        assert digest(disk) == before, 'network logger changed the guest disk'
        subprocess.run(['fsck.fat', '-n', disk], check=True, stdout=subprocess.DEVNULL)
        print(nic, 'PASS UDP retained/live boot and shell, exact offsets, invalid target rejection, '
              'flush, disable silence, new run replay and unchanged disk', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--nic', action='append', choices=('e1000', 'rtl8139', 'e1000e', 'virtio-net-pci'))
    args = parser.parse_args()
    for adapter in args.nic or ('e1000', 'rtl8139', 'e1000e', 'virtio-net-pci'):
        verify(adapter)
