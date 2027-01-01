"""Boot a supplied UEFI installer ISO in QEMU without COM1, using only disposable disks."""
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import time
import zlib

ROOT = Path(__file__).resolve().parents[1]
MIB = 1 << 20
KEYS = {' ': 'spc', '/': 'slash', '\n': 'ret'}


def boot(work, disk, iso, commands):
    trace = work / 'debugcon.log'
    trace.write_bytes(b'')
    args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '512M',
            '-display', 'none', '-serial', 'none', '-monitor', 'stdio', '-no-reboot',
            '-debugcon', f'file:{trace}', '-global', 'isa-debugcon.iobase=0xe9',
            '-netdev', 'user,id=n,dhcpstart=10.0.2.31', '-device', 'e1000,netdev=n',
            '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
            '-drive', f'file={disk},format=raw,if=none,id=dst',
            '-device', 'ide-hd,drive=dst,bus=ide.0,bootindex=2']
    if iso:
        args += ['-drive', f'file={iso},format=raw,media=cdrom,if=none,id=cd,readonly=on',
                 '-device', 'ide-cd,drive=cd,bus=ide.1,bootindex=1']
    with sp.Popen(args, stdin=sp.PIPE, stdout=sp.DEVNULL, bufsize=0) as guest:
        def wait(marker, start=0, timeout=90):
            deadline = time.monotonic() + timeout
            while guest.poll() is None and time.monotonic() < deadline:
                if marker in trace.read_bytes()[start:]:
                    return
                time.sleep(0.1)
            raise RuntimeError(f'Missing {marker!r}, trace tail {trace.read_bytes()[-512:]!r}')

        try:
            wait(b'[BOOT] shell ready')
            wait(b'[CUR] draw col=9 ')
            for command in commands:
                for char in command + '\n':
                    guest.stdin.write(f'sendkey {KEYS.get(char, char)} 35\n'.encode())
                    time.sleep(0.070)
                # A fresh idle cursor at the empty prompt signals completion.
                # Verify effects independently below after QEMU closes the image.
                wait(b'[CUR] draw col=9 ', trace.stat().st_size, 240 if command.startswith('install ') else 20)
                print('PS/2', command, flush=True)
            guest.stdin.write(b'quit\n')
            if guest.wait(timeout=10) != 0:
                raise RuntimeError('QEMU exited abnormally')
        finally:
            if guest.poll() is None:
                guest.kill()


def test(iso):
    if not iso.is_file():
        raise ValueError('installer ISO must be a regular file')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        disk, esp = work / 'disk.img', work / 'esp.img'
        with disk.open('xb') as out:
            out.truncate(258 * MIB)
        sp.run(['sfdisk', disk], input=b'label: gpt\nstart=2048, size=524288, type=U\n',
               check=True, stdout=sp.DEVNULL)
        with esp.open('xb') as out:
            out.truncate(256 * MIB)
        sp.run(['mkfs.fat', '-F', '32', '-s', '4', '-i', 'AC121234', esp], check=True)
        with disk.open('r+b') as out, esp.open('rb') as src:
            out.seek(MIB)
            shutil.copyfileobj(src, out)
        # Compare against the exact ISO, even if a different kernel has since been built.
        elf = work / 'kernel.elf'
        sp.run(['xorriso', '-osirrox', 'on', '-indev', iso, '-extract', '/kernel.elf', elf],
               check=True, stdout=sp.DEVNULL, stderr=sp.PIPE)
        for medium, host, commands in [
            (iso, 'standalone', ['mount /src iso9660 sr0', 'mount /dst fat32 sda1 rw',
                                 'hostname standalone', 'config network dhcp', 'install /src /dst', 'umount /dst']),
            (None, 'rebooted', ['mount /dst fat32 sda1 rw', 'hostname rebooted', 'config save /dst', 'umount /dst']),
        ]:
            boot(work, disk, medium, commands)
            with disk.open('rb') as source, esp.open('wb') as out:
                source.seek(MIB)
                for _ in range(256):
                    out.write(source.read(MIB))
            sp.run(['fsck.fat', '-n', esp], check=True)
            if sp.check_output(['mtype', '-i', esp, '::/kernel.elf']) != elf.read_bytes():
                raise RuntimeError('installed kernel differs from the ISO')
            data = sp.check_output(['mtype', '-i', esp, '::/VIBRA.CFG'])
            body, footer = data.rsplit(b'crc32=', 1)
            if footer != f'{zlib.crc32(body):08X}\n'.encode():
                raise RuntimeError('configuration CRC mismatch')
            header, remaining = body.split(b'\n', 1)
            if header != b'VIBRA3 AC121234':
                raise RuntimeError('unexpected configuration version or volume')
            files = {}
            for path in ('/etc/hostname', '/etc/network.conf', '/etc/netlog.conf', '/etc/sshd.conf', '/etc/fstab', '/etc/passwd'):
                line, remaining = remaining.split(b'\n', 1)
                prefix = f'file={path} bytes='.encode()
                if not line.startswith(prefix):
                    raise RuntimeError('unexpected configuration file')
                size = int(line[len(prefix):])
                if size > 4096 or remaining[size:size+1] != b'\n':
                    raise RuntimeError('invalid configuration file size')
                files[path], remaining = remaining[:size], remaining[size+1:]
            if remaining or files['/etc/hostname'] != host.encode():
                raise RuntimeError('unexpected retained hostname or trailing configuration')
            net = files['/etc/network.conf'].decode()
            if 'mode=dhcp\n' not in net or 'dns=10.0.2.3\n' not in net:
                raise RuntimeError('unexpected retained network configuration')
        print('PASS: no COM1, PS/2 install, disk-only boot, retained network profile and CRC')


if __name__ == '__main__':
    test(Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else ROOT / 'build/vibra-installer.iso')
