#!/usr/bin/env python3
"""OpenSSH interoperability on an isolated, read-only-to-guest FAT32 image."""
import argparse
import base64
import hashlib
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def host_seed(private):
    # Convert our freshly generated, unencrypted OpenSSH Ed25519 fixture.
    lines = private.read_bytes().splitlines()
    raw = base64.b64decode(b''.join(lines[1:-1]), validate=True)
    assert raw.startswith(b'openssh-key-v1\0')
    cursor = len(b'openssh-key-v1\0')

    def field():
        nonlocal cursor
        length = struct.unpack_from('>I', raw, cursor)[0]
        cursor += 4
        value = raw[cursor:cursor + length]
        assert len(value) == length
        cursor += length
        return value

    assert field() == b'none' and field() == b'none' and field() == b''
    assert struct.unpack_from('>I', raw, cursor)[0] == 1
    cursor += 4
    field()
    secret = field()
    assert secret[:4] == secret[4:8]
    raw, cursor = secret, 8
    assert field() == b'ssh-ed25519'
    public = field()
    expanded = field()
    assert len(public) == 32 and len(expanded) == 64
    assert expanded[32:] == public
    return expanded[:32]


def verify(nic, entropy=True):
    with tempfile.TemporaryDirectory(prefix='vibra-ssh-') as tmp, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as log_peer:
        temp = Path(tmp)
        log_peer.bind(('127.0.0.1', 0))
        log_peer.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024 * 1024)
        log_peer.settimeout(0.2)
        log_port = log_peer.getsockname()[1]
        for name in ('host', 'client', 'other'):
            subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '',
                            '-f', str(temp / name)], check=True)
        seed = host_seed(temp / 'host')
        (temp / 'host.seed').write_bytes(seed)
        (temp / 'bad31.seed').write_bytes(seed[:31])
        (temp / 'bad33.seed').write_bytes(seed + b'\0')
        (temp / 'invalid.pub').write_bytes(b'ssh-ed25519 !!!invalid!!!\n')
        with socket.socket() as reserve:
            reserve.bind(('127.0.0.1', 0))
            port = reserve.getsockname()[1]
        public = (temp / 'host.pub').read_text().split()
        known = temp / 'known_hosts'
        known.write_text(f'[127.0.0.1]:{port} {public[0]} {public[1]}\n')
        disk, log = temp / 'fat.img', temp / 'serial.log'
        with disk.open('xb') as image:
            image.truncate(64 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', disk], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
        for src, dst in [(ROOT / 'limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                         (ROOT / 'limine.conf', 'limine/limine.conf'),
                         (ROOT / 'target/x86_64-unknown-none/release/vibra', 'kernel.elf'),
                         (temp / 'host.seed', 'host.seed'),
                         (temp / 'client.pub', 'client.pub'),
                         (temp / 'bad31.seed', 'bad31.seed'),
                         (temp / 'bad33.seed', 'bad33.seed'),
                         (temp / 'invalid.pub', 'invalid.pub')]:
            subprocess.run(['mcopy', '-i', disk, src, '::/' + dst], check=True)
        before = hashlib.sha256(disk.read_bytes()).digest()
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '256M', '-M', 'q35',
                '-cpu', 'max' if entropy else 'max,-rdrand', '-display', 'none', '-monitor', 'none', '-serial', 'stdio',
                '-no-reboot', '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={disk},format=raw', '-netdev',
                f'user,id=n,hostfwd=tcp:127.0.0.1:{port}-:22', '-device', f'{nic},netdev=n']
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            def wait_for(marker, pos=0, seconds=50):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline and guest.poll() is None:
                    data = log.read_bytes()[pos:]
                    if marker in data:
                        return
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    time.sleep(0.1)
                raise RuntimeError(f'{nic} missing {marker!r}')

            def send(command):
                pos = log.stat().st_size
                for value in (command + '\r').encode():
                    guest.stdin.write(bytes([value]))
                    guest.stdin.flush()
                    time.sleep(0.025)
                return pos

            def ssh(command=None, key='client', user='vibra', success=True, extra=()):
                argv = ['ssh', '-F', '/dev/null', '-T', '-p', str(port),
                    '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes',
                    '-o', 'StrictHostKeyChecking=yes', '-o', f'UserKnownHostsFile={known}',
                    '-o', 'GlobalKnownHostsFile=/dev/null', '-o', 'ConnectTimeout=12',
                    '-o', 'ConnectionAttempts=1', '-i', str(temp / key),
                    *extra, f'{user}@127.0.0.1']
                if command is not None:
                    argv.append(command)
                result = subprocess.run(argv, stdin=subprocess.DEVNULL,
                                        capture_output=True, timeout=40,
                                        env={**os.environ, "LC_ALL": "C"})
                if success:
                    assert result.returncode == 0, (command, result.returncode, result.stderr)
                else:
                    assert result.returncode != 0, (command, result.stdout, result.stderr)
                time.sleep(0.3)
                return result

            def broken_handshake(payload):
                # Exercise the guest SSH parser through QEMU's actual TCP path.
                # Reading the banner confirms that this connection reached it.
                with socket.create_connection(('127.0.0.1', port), timeout=12) as peer:
                    peer.settimeout(12)
                    banner = b''
                    while b'\n' not in banner and len(banner) < 256:
                        block = peer.recv(256)
                        assert block, 'server dropped connection before its banner'
                        banner += block
                    assert banner.startswith(b'SSH-2.0-'), banner
                    if payload:
                        peer.sendall(payload)
                    # Close abruptly before authentication or key exchange.
                time.sleep(0.3)

            def refused(command, error):
                pos = send(command)
                wait_for(b'SSH refused ' + error, pos)
                wait_for(b'vibra:/>', pos)
                assert b'SSH listening' not in log.read_bytes()[pos:]

            try:
                wait_for(b'vibra:/>')
                time.sleep(0.3)
                if nic == 'e1000e':
                    wait_for(b'Intel PCIe enabled', send('ifconfig up'))
                    wait_for(b'DHCP bound', send('dhcp'))
                wait_for(b'OK (fat32, ro)', send('mount /keys fat32 sda ro'))
                if entropy:
                    refused('sshd /keys/bad31.seed /keys/client.pub', b'InvalidHostKey')
                    refused('sshd /keys/bad33.seed /keys/client.pub', b'InvalidHostKey')
                    refused('sshd /keys/host.seed /keys/invalid.pub', b'InvalidAuthorizedKey')
                    wait_for(b'Network log enabled, retained', send(f'netlog on 10.0.2.2 {log_port}'))
                    wait_for(b'SSH listening', send('sshd /keys/host.seed /keys/client.pub'))
                    assert b'Vibra' in ssh('version').stdout
                    # Both streams must reach the host while SSH owns the foreground.
                    log_streams = {b'boot': bytearray(), b'shell': bytearray()}
                    deadline = time.monotonic() + 15
                    while time.monotonic() < deadline:
                        try:
                            datagram = log_peer.recv(2048)
                        except socket.timeout:
                            continue
                        fields = dict(field.split(b'=', 1) for field in datagram.split()[7:])
                        log_streams[fields[b'stream']].extend(bytes.fromhex(fields[b'hex'].decode()))
                        if b'[BOOT]' in log_streams[b'boot'] and b'SSH listening' in log_streams[b'shell']:
                            break
                    assert b'[BOOT]' in log_streams[b'boot'], 'boot log export stalled during SSH'
                    assert b'SSH listening' in log_streams[b'shell'], 'live shell log export stalled during SSH'

                    denied = ssh('version', key='other', success=False)
                    assert b'Permission denied' in denied.stderr, denied.stderr
                    wrong_user = ssh('version', user='root', success=False)
                    assert b'Permission denied' in wrong_user.stderr, wrong_user.stderr
                    password = ssh('version', success=False,
                                   extra=('-o', 'PubkeyAuthentication=no',
                                          '-o', 'PreferredAuthentications=password'))
                    assert b'Permission denied' in password.stderr, password.stderr
                    assert ssh('uptime').stdout.strip()
                    assert b'10.0.2.' in ssh('net').stdout
                    unknown = ssh('unknown-command', success=False)
                    assert b'exec request failed' in unknown.stderr, unknown.stderr
                    shell = ssh(success=False)
                    assert b'shell request failed' in shell.stderr, shell.stderr
                    pty = ssh('version', success=False, extra=('-tt',))
                    assert b'PTY allocation request failed' in pty.stderr, pty.stderr
                    forwarded = ssh(success=False, extra=('-W', '127.0.0.1:22'))
                    assert b'open failed' in forwarded.stderr, forwarded.stderr
                    broken_handshake(b'SSH-1.5-unsupported-test\r\n')
                    assert b'Vibra' in ssh('version').stdout
                    broken_handshake(b'SSH-2.0-malformed-test\r\n' + b'\xff' * 16)
                    assert b'Vibra' in ssh('version').stdout
                    broken_handshake(b'')
                    assert b'Vibra' in ssh('version').stdout
                    pos = log.stat().st_size
                    guest.stdin.write(b'\x03')
                    guest.stdin.flush()
                    wait_for(b'vibra:/>', pos)
                    wait_for(b'SSH listening', send('sshd /keys/host.seed /keys/client.pub'))
                    assert b'Vibra' in ssh('version').stdout
                    guest.stdin.write(b'\x03')
                    guest.stdin.flush()
                    time.sleep(0.5)
                else:
                    refused('sshd /keys/host.seed /keys/client.pub', b'Entropy')
                    # A second attempt must remain closed and keep the console usable.
                    refused('sshd /keys/host.seed /keys/client.pub', b'Entropy')
            except Exception:
                print(log.read_text(errors='replace')[-6000:])
                raise
            finally:
                guest.terminate()
                guest.wait(timeout=10)
        assert hashlib.sha256(disk.read_bytes()).digest() == before, 'SSH changed the guest disk'
        subprocess.run(['fsck.fat', '-n', disk], check=True, stdout=subprocess.DEVNULL)
        if entropy:
            print(nic, 'invalid key files rejected, OpenSSH host pin, public-key auth, request rejection, malformed/disconnected recovery, exec, reconnect, cancellation and unchanged disk OK', flush=True)
        else:
            print(nic, 'RDRAND unavailable, SSH refused Entropy, console recovered and unchanged disk OK', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--nic', action='append', choices=('e1000', 'rtl8139', 'e1000e', 'virtio-net-pci'))
    parser.add_argument('--no-entropy', action='store_true',
                        help='run only the guest RDRAND-unavailable rejection check')
    args = parser.parse_args()
    if args.no_entropy:
        for adapter in args.nic or ('e1000',):
            verify(adapter, entropy=False)
    else:
        for adapter in args.nic or ('e1000', 'rtl8139', 'e1000e', 'virtio-net-pci'):
            verify(adapter)
        verify('e1000', entropy=False)
