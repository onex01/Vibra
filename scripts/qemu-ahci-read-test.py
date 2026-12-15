"""Read a synthetic SATA FAT32 volume through AHCI, without guest writes."""

import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time


def digest(path):
    with path.open('rb') as image:
        return hashlib.file_digest(image, 'sha256').hexdigest()


def check_probe_order(trace):
    # OVMF also uses AHCI. Check writes after the last HBA reset (Vibra's
    # GHC.HR) on the data disk's port, not the firmware's IDENTIFY/reads.
    _, found, guest = trace.rpartition(b': HBA reset\n')
    if not found:
        raise RuntimeError('missing HBA reset trace')
    writes = re.findall(rb'\[1\]: port write \[reg:(\w+)\] @ 0x\w+: 0x([0-9a-fA-F]+)', guest)
    phase = 0
    for register, raw in writes:
        value = int(raw, 16)
        if register == b'PxCI' and value:
            if value != 1 or phase != 3:
                raise RuntimeError('expected SError acknowledgement, FRE, ST, then slot 0 issue on port 1')
            return
        if register == b'PxSERR' and value & (1 << 26) and phase == 0:
            phase = 1
        if register == b'PxCMD' and value & 1:
            if phase != 2 or not value & 0x10:
                raise RuntimeError('AHCI started command engine without prior FIS receive setup')
            phase = 3
        elif register == b'PxCMD' and value & 0x10:
            if phase == 0:
                raise RuntimeError('AHCI enabled FRE before acknowledging SError')
            phase = 2
    raise RuntimeError('missing port 1 command issue trace')


def main():
    os.chdir(Path(__file__).resolve().parent.parent)
    build = Path('build')
    serial = build / 'qemu-ahci-read.log'
    stderr = build / 'qemu-ahci-read-stderr.log'
    trace = build / 'qemu-ahci-read-ide.log'
    report = build / 'ahci-read-test-status.txt'
    for log in (serial, stderr, trace, report):
        log.write_bytes(b'')
    ready_timeout = int(os.getenv('BOOT_READY_TIMEOUT', '90'))
    test_timeout = int(os.getenv('AHCI_READ_TEST_TIMEOUT', '150'))
    marker = b'VIBRA-AHCI-read-only canary'
    prompt = b'vibra:/>'

    with tempfile.TemporaryDirectory(dir=build) as temp:
        disk = Path(temp) / 'sata.img'
        boot = Path(temp) / 'boot.img'
        events = Path(temp) / 'trace-events.txt'
        shutil.copyfile(build / 'hdd.img', boot)
        events.write_text('ahci_reset\nahci_port_write\nide_dma_cb\nide_sector_write\n')
        with disk.open('xb') as image:
            image.truncate(48 * 1024 * 1024)
        subprocess.run(['mkfs.fat', '-F', '32', '-n', 'AHCIPROBE', disk], check=True)
        subprocess.run(['mcopy', '-i', disk, '-', '::/PROBE.TXT'], input=marker + b'\n', check=True)
        before = digest(disk)
        # QEMU's ide-hd rejects readonly=on. Snapshot overlays protect both
        # input files. Trace IDE data transfers so overlay metadata writes
        # do not count as guest I/O. The guest runs read-only commands.
        args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
                '-nodefaults', '-device', 'VGA', '-display', 'none', '-no-reboot',
                '-monitor', 'stdio', '-serial', f'file:{serial}',
                '-trace', f'events={events},file={trace}',
                '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
                '-drive', f'if=none,id=boot,file={boot},format=raw,snapshot=on',
                '-device', 'ide-hd,drive=boot,bus=ide.0,bootindex=1',
                '-drive', f'if=none,id=test,file={disk},format=raw,snapshot=on',
                '-device', 'ide-hd,drive=test,bus=ide.1']

        def wait(stage, until, ready):
            while time.monotonic() < until:
                data = serial.read_bytes()
                if qemu.poll() is not None or any(tag in data for tag in (b'PANIC', b'FATAL', b'FAIL-STOP')):
                    raise RuntimeError(f'{stage}: guest failed')
                if ready(data):
                    return data
                time.sleep(0.1)
            raise RuntimeError(f'{stage}: timeout')

        def command(text, expected):
            start = serial.stat().st_size
            keys = {' ': 'spc', '/': 'slash', '.': 'dot', '\n': 'ret'}
            for char in text + '\n':
                key = keys.get(char, char)
                qemu.stdin.write(f'sendkey {key} 30\n'.encode())
                time.sleep(0.05)
            wait(text, deadline, lambda output: prompt in output[start:].partition(expected)[2])

        with stderr.open('wb') as errors, subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=errors, bufsize=0
        ) as qemu:
            try:
                deadline = time.monotonic() + test_timeout
                output = wait('boot', min(deadline, time.monotonic() + ready_timeout),
                              lambda data: prompt in data.partition(b'[BOOT] Step 9: Filesystem')[2])
                for expected in (b'[AHCI] Port 1: ATA (', b'98304 sectors of 512 B, logical 512 B', b'[BLK] sdb: 98304'):
                    if expected not in output:
                        raise RuntimeError(f'missing SATA probe marker {expected!r}')
                command('mount /mnt fat32 sdb', b'OK (fat32, ro)')
                command('cat /mnt/probe.txt', marker)
                qemu.stdin.write(b'quit\n')
                if qemu.wait(timeout=10):
                    raise RuntimeError(f'QEMU exit {qemu.returncode}')
            finally:
                if qemu.poll() is None:
                    qemu.kill()

        transfers = trace.read_bytes()
        check_probe_order(transfers)
        if b'cmd=DMA READ' not in transfers:
            raise RuntimeError('missing IDE DMA read trace')
        if before != digest(disk) or any(event in transfers for event in (b'cmd=DMA WRITE', b'cmd=DMA TRIM', b'ide_sector_write')):
            raise RuntimeError('unexpected guest ATA write')
    message = ('PASS: AHCI init order, SATA IDENTIFY and capacity, read-only FAT32 mount, '
               'file canary, zero traced writes')
    report.write_text(message + '\n')
    print(message)


if __name__ == '__main__':
    main()
