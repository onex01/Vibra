#!/usr/bin/env python3
"""Verify nonblocking ICMP echo reception using Ethernet frames over QEMU socket netdev."""
import argparse
import hashlib
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
GUEST_MAC = bytes.fromhex('525400123456')
PEER_MAC = bytes.fromhex('020000000077')
GUEST_IP = bytes((10, 0, 2, 15))
PEER_IP = bytes((10, 0, 2, 77))
PAYLOAD = b'vibra-icmp-raw-test\x00\xff'


def checksum(data):
    if len(data) % 2:
        data += b'\x00'
    total = sum(struct.unpack('!' + 'H' * (len(data) // 2), data))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    return (~total) & 0xffff


def ethernet(kind, payload):
    frame = GUEST_MAC + PEER_MAC + struct.pack('!H', kind) + payload
    return frame.ljust(60, b'\x00')


def echo_request(sequence):
    icmp = bytearray(struct.pack('!BBHHH', 8, 0, 0, 0x7711, sequence) + PAYLOAD)
    struct.pack_into('!H', icmp, 2, checksum(bytes(icmp)))
    header = bytearray(struct.pack('!BBHHHBBH4s4s', 0x45, 0, 20 + len(icmp),
                                   sequence, 0x4000, 64, 1, 0, PEER_IP, GUEST_IP))
    struct.pack_into('!H', header, 10, checksum(bytes(header)))
    return ethernet(0x0800, bytes(header) + bytes(icmp))


def arp_reply():
    return ethernet(0x0806, struct.pack('!HHBBH', 1, 0x0800, 6, 4, 2)
                    + PEER_MAC + PEER_IP + GUEST_MAC + GUEST_IP)


def is_arp_request(frame):
    return (len(frame) >= 42 and frame[12:14] == b'\x08\x06'
            and frame[14:22] == b'\x00\x01\x08\x00\x06\x04\x00\x01'
            and frame[22:28] == GUEST_MAC and frame[28:32] == GUEST_IP
            and frame[38:42] == PEER_IP)


def is_echo_reply(frame):
    return len(frame) >= 42 and frame[12:14] == b'\x08\x00' and frame[23] == 1


def validate_echo_reply(frame):
    assert frame[:6] == PEER_MAC and frame[6:12] == GUEST_MAC, 'wrong Ethernet addresses'
    packet = frame[14:]
    assert packet[0] == 0x45, 'unexpected IPv4 header'
    size = struct.unpack_from('!H', packet, 2)[0]
    assert 28 <= size <= len(packet), 'invalid IPv4 size'
    assert checksum(packet[:20]) == 0, 'invalid IPv4 checksum'
    assert packet[12:16] == GUEST_IP and packet[16:20] == PEER_IP, 'wrong IPv4 addresses'
    icmp = packet[20:size]
    assert checksum(icmp) == 0, 'invalid ICMP checksum'
    assert icmp[:2] == b'\x00\x00', 'expected ICMP echo reply'
    assert icmp[4:8] == struct.pack('!HH', 0x7711, 2), 'wrong ICMP identity or sequence'
    assert icmp[8:] == PAYLOAD, 'echo payload changed'


class EthernetPeer:
    def __init__(self, connection):
        self.connection = connection
        self.buffer = bytearray()
        self.connection.settimeout(0.05)

    def send(self, frame):
        self.connection.sendall(struct.pack('!I', len(frame)) + frame)

    def wait(self, predicate, deadline, guest):
        while time.monotonic() < deadline and guest.poll() is None:
            while len(self.buffer) >= 4:
                length = struct.unpack_from('!I', self.buffer)[0]
                assert 0 < length <= 65536, 'invalid QEMU Ethernet frame size'
                if len(self.buffer) < 4 + length:
                    break
                frame = bytes(self.buffer[4:4 + length])
                del self.buffer[:4 + length]
                if predicate(frame):
                    return frame
            try:
                data = self.connection.recv(65536)
            except socket.timeout:
                continue
            if not data:
                raise RuntimeError('QEMU Ethernet socket closed')
            self.buffer.extend(data)
            assert len(self.buffer) <= 2 * 65536, 'unbounded QEMU Ethernet input'
        raise RuntimeError('expected Ethernet frame was not received before deadline')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').digest()


def verify(nic, kernel):
    with tempfile.TemporaryDirectory(prefix='vibra-icmp-rx-') as tmp, socket.socket() as server:
        temp = Path(tmp)
        server.bind(('127.0.0.1', 0))
        server.listen(1)
        server.settimeout(20)
        port = server.getsockname()[1]
        disk, log = temp / 'fat.img', temp / 'serial.log'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for source, destination in [
                (ROOT / 'limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                (ROOT / 'limine.conf', 'limine/limine.conf'), (kernel, 'kernel.elf')]:
            subprocess.run(['mcopy', '-i', disk, source, '::/' + destination], check=True)
        before = digest(disk)
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-cpu', 'max', '-display', 'none', '-monitor', 'none', '-serial', 'stdio',
                '-no-reboot', '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev',
                f'socket,id=n,connect=127.0.0.1:{port}', '-device',
                f'{nic},netdev=n,mac=52:54:00:12:34:56']
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            connection = None

            def wait_uart(marker, offset, deadline):
                while time.monotonic() < deadline and guest.poll() is None:
                    data = log.read_bytes()[offset:]
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    if marker in data:
                        return data
                    time.sleep(0.01)
                raise RuntimeError(f'{nic} missing actual console output {marker!r}')

            def send_serial(command):
                offset = log.stat().st_size
                for value in (command + '\r').encode():
                    guest.stdin.write(bytes((value,)))
                    guest.stdin.flush()
                    time.sleep(0.02)
                return offset

            try:
                connection, _ = server.accept()
                peer = EthernetPeer(connection)
                wait_uart(b'vibra:/>', 0, time.monotonic() + 60)
                # This source has not sent ARP. The guest must request its MAC
                # without waiting for a response in the input polling loop.
                started = time.monotonic()
                peer.send(echo_request(1))
                peer.wait(is_arp_request, started + 1.5, guest)
                offset = send_serial('version')
                data = wait_uart(b'  Git state    : ', offset, started + 2.0)
                assert b'Vibra Kernel v' in data, 'version result replaced by command echo'
                marker = data.index(b'  Git state    : ')
                wait_uart(b'vibra:/>', offset + marker, started + 2.0)
                elapsed = time.monotonic() - started
                # Only now fill the ARP cache and verify a real echo response.
                peer.send(arp_reply())
                peer.send(echo_request(2))
                reply = peer.wait(is_echo_reply, time.monotonic() + 5, guest)
                validate_echo_reply(reply)
                send_serial('reboot')
                assert guest.wait(timeout=20) == 0, 'abnormal guest reboot'
            except Exception:
                print(log.read_text(errors='replace')[-6000:])
                raise
            finally:
                if connection is not None:
                    connection.close()
                if guest.poll() is None:
                    guest.terminate()
                    try:
                        guest.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        guest.kill()
                        guest.wait(timeout=5)
        assert digest(disk) == before, 'ICMP reception changed the guest disk'
        subprocess.run(['fsck.fat', '-n', disk], check=True, stdout=subprocess.DEVNULL)
        print(nic, f'PASS ICMP ARP miss with responsive console in {elapsed:.3f}s, '
              'resolved echo payload/checksums and unchanged disk', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--nic', action='append', choices=('e1000', 'rtl8139', 'virtio-net-pci'))
    parser.add_argument('--kernel', type=Path, default=ROOT / 'target/x86_64-unknown-none/release/vibra')
    args = parser.parse_args()
    for adapter in args.nic or ('e1000', 'virtio-net-pci'):
        verify(adapter, args.kernel.resolve())
