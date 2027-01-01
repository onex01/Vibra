"""Exercise an existing field image via xHCI, PS/2, no COM1, with a SATA decoy."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def boot(work, usb, sata, expected, second=None):
    trace = work / 'debugcon.log'
    trace.write_bytes(b'')
    args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '512M',
            '-display', 'none', '-serial', 'none', '-monitor', 'stdio', '-no-reboot',
            '-debugcon', f'file:{trace}', '-global', 'isa-debugcon.iobase=0xe9',
            '-netdev', 'user,id=n', '-device', 'e1000e,netdev=n',
            '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
            '-drive', f'file={sata},format=raw,if=none,id=ssd',
            '-device', 'ide-hd,drive=ssd,bus=ide.0,bootindex=2',
            '-device', 'nec-usb-xhci,id=x',
            '-drive', f'file={usb},format=raw,if=none,id=stick',
            '-device', 'usb-storage,drive=stick,bus=x.0,bootindex=1']
    disks = [usb, sata]
    if second is not None:
        args += ['-drive', f'file={second},format=raw,if=none,id=second',
                 '-device', 'usb-storage,drive=second,bus=x.0']
        disks.append(second)
    before = [digest(p) for p in disks]
    with sp.Popen(args, stdin=sp.PIPE, stdout=sp.DEVNULL, bufsize=0) as guest:
        def wait(marker, offset=0):
            deadline = time.monotonic() + 90
            while guest.poll() is None and time.monotonic() < deadline:
                data = trace.read_bytes()[offset:]
                if marker in data:
                    return data
                time.sleep(0.1)
            raise RuntimeError(f'Missing {marker!r}, tail {trace.read_bytes()[-650:]!r}')

        def send(command):
            for char in command.split():
                guest.stdin.write(f'sendkey {char} 35\n'.encode())
                time.sleep(0.08)

        try:
            wait(b'[BOOT] shell ready')
            wait(b'[CUR] draw col=9 ')
            start = trace.stat().st_size
            send('d i a g spc f i e l d ret')
            data = wait(b'write_delta=', start)
            wait(b'\n', start + data.index(b'write_delta='))
            data = trace.read_bytes()[start:]
            line = data[data.index(b'[FIELD]'):].splitlines()[0]
            print(line.decode(), flush=True)
            if expected not in line or not line.endswith(b'write_delta=0'):
                raise RuntimeError('unexpected probe result')
            wait(b'[CUR] draw col=9 ', start + data.index(b'[FIELD]'))
            # With -no-reboot QEMU must exit on the guest's reset request.
            send('r e b o o t ret')
            if guest.wait(timeout=20) != 0:
                raise RuntimeError('abnormal QEMU exit')
        finally:
            if guest.poll() is None:
                guest.kill()
    if before != [digest(p) for p in disks]:
        raise RuntimeError('guest modified a disk')


def test(source):
    if not source.is_file():
        raise ValueError('supply a regular field image')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        usb, sata = work / 'usb.img', work / 'sata.img'
        shutil.copyfile(source, usb)
        # Match the GPT label on the internal disk. It must never be the probe target.
        shutil.copyfile(source, sata)
        sp.run(['mdel', '-i', f'{sata}@@1048576', '::/EFI/BOOT/BOOTX64.EFI'], check=True)
        # The GPT backup remains at the end of the image on a larger stick.
        with usb.open('r+b') as stick:
            stick.truncate(256 * 1024 * 1024)
        esp = f'{usb}@@1048576'
        config = sp.check_output(['mtype', '-i', esp, '::/limine/limine.conf'])
        if [line.strip() for line in config.splitlines() if b'cmdline:' in line] != [b'cmdline: log=ram']:
            raise RuntimeError('expected RAM-only logging')
        boot(work, usb, sata, b'PROBE PASS 262147 bytes sdb1 FAT32 ro')
        second = work / 'second.img'
        shutil.copyfile(sata, second)
        boot(work, usb, sata, b'PROBE SKIP ambiguous USB FAT32 VIBRA-CHECK', second)
        # Leave both headers intact but damage the last byte covered by the
        # backup array CRC on stick 2. It must no longer qualify as a target.
        with second.open('r+b') as disk:
            disk.seek(-512, os.SEEK_END)
            header = disk.read(512)
            table = int.from_bytes(header[72:80], 'little') * 512
            length = int.from_bytes(header[80:84], 'little') * int.from_bytes(header[84:88], 'little')
            if not (0 < table < table + length <= second.stat().st_size - 512):
                raise RuntimeError('unexpected backup array geometry')
            disk.seek(table + length - 1)
            value = disk.read(1)[0]
            disk.seek(-1, os.SEEK_CUR)
            disk.write(bytes([value ^ 1]))
        boot(work, usb, sata, b'PROBE PASS 262147 bytes sdb1 FAT32 ro', second)
        probe = bytearray(sp.check_output(['mtype', '-i', esp, '::/PROBE.BIN']))
        probe[-1] ^= 1
        sp.run(['mcopy', '-o', '-i', esp, '-', '::/PROBE.BIN'], input=probe, check=True)
        boot(work, usb, sata, b'PROBE FAIL sdb1 offset=262146 mismatch expected=9b got=9a')
        print('PASS xHCI UEFI without COM1, PS/2, duplicate labels, GPT mirror, probe mismatch, reboot, disks unchanged')


if __name__ == '__main__':
    test(Path(sys.argv[1]).resolve())
