#!/usr/bin/env python3
"""Cancel FAT ownership scanning with a USB keyboard on the storage xHCI."""

import filecmp
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time


PROMPT = b'vibra:/>'
KEYS = {' ': 'spc', '/': 'slash', '.': 'dot', '-': 'minus', '\n': 'ret'}


def main():
    os.chdir(Path(__file__).resolve().parent.parent)
    build = Path('build')
    serial = build / 'qemu-usb-move-cancel.log'
    monitor = build / 'qemu-usb-move-cancel-monitor.log'
    trace = build / 'qemu-usb-move-cancel-trace.log'
    for log in (serial, monitor, trace):
        log.write_bytes(b'')

    with tempfile.TemporaryDirectory(dir=build) as directory:
        temp = Path(directory)
        boot, disk, before = (temp / n for n in ('boot.img', 'source.img', 'source.before'))
        sp.run(['cp', '--sparse=always', build / 'hdd.img', boot], check=True)
        with disk.open('xb') as f:
            f.truncate(64 * 1024 * 1024)
        sp.run(['mkfs.fat', '-F', '32', '-s', '1', disk], check=True)
        sp.run(['mcopy', '-i', disk, '-', '::/KEEP.TXT'], input=b'source canary\n', check=True)
        # The scan must walk this unrelated file's chain across many FAT sectors.
        sp.run(['mcopy', '-i', disk, '-', '::/CHAIN.BIN'], input=bytes(4 * 1024 * 1024), check=True)
        sp.run(['cp', '--sparse=always', disk, before], check=True)

        cmd = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35,i8042=off', '-m', '256M',
               '-display', 'none', '-monitor', 'stdio', '-serial', f'file:{serial}',
               '-trace', f'enable=scsi_disk_dma_command_READ,file={trace}',
               '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
               '-drive', f'file={boot},format=raw,snapshot=on',
               '-drive', f'if=none,id=source,file={disk},format=raw,iops_rd=80',
               '-device', 'nec-usb-xhci,id=xhci',
               '-device', 'usb-storage,bus=xhci.0,port=1,drive=source',
               '-device', 'usb-kbd,bus=xhci.0,port=2']
        with monitor.open('wb') as output, sp.Popen(
            cmd, stdin=sp.PIPE, stdout=output, stderr=sp.STDOUT, bufsize=0,
        ) as guest:
            def send(line):
                guest.stdin.write(line.encode() + b'\n')

            def wait(stage, ready, seconds=15):
                deadline = time.monotonic() + seconds
                while time.monotonic() < deadline and guest.poll() is None:
                    data = serial.read_bytes()
                    if any(mark in data for mark in (b'PANIC', b'[FATAL]', b'FAIL-STOP')):
                        break
                    if ready(data):
                        return data
                    time.sleep(0.02)
                raise RuntimeError(f'{stage}: see {serial}, {trace}, {monitor}')

            def type_text(command):
                for char in command:
                    send(f'sendkey {KEYS.get(char, char)} 35')
                    time.sleep(0.06)

            def result(start, marker):
                return wait(marker, lambda data: PROMPT in data[start:].partition(marker)[2])[start:]

            def command(text, marker):
                start = serial.stat().st_size
                type_text(text + '\n')
                return result(start, marker)

            try:
                boot_log = wait('boot', lambda data: PROMPT in data,
                                int(os.getenv('BOOT_READY_TIMEOUT', '90')))
                assert b'[xHCI] HID keyboard ready' in boot_log, serial
                command('mount /mnt auto sdb rw', b'OK (fat32, rw)')
                for key in ('c', 'z'):
                    type_text('mv /mnt/keep.txt /tmp/target')
                    start = serial.stat().st_size
                    reads = trace.read_bytes().count(b'scsi_disk_dma_command_READ')
                    send('sendkey ret 35')
                    wait('in-flight FAT reads', lambda _: trace.read_bytes().count(
                        b'scsi_disk_dma_command_READ') >= reads + 20)
                    send(f'sendkey ctrl-{key} 80')
                    result(start, b'Operation cancelled (checking move source)')
                    command('cat /mnt/keep.txt', b'source canary')
                    command('cat /tmp/target', b'cat: /tmp/target: File or directory not found')

                send('quit')
                assert guest.wait(timeout=10) == 0, monitor
            finally:
                if guest.poll() is None:
                    guest.kill()

        assert filecmp.cmp(disk, before, shallow=False), 'cancelling mv modified its source disk'
    print('PASS: USB HID Ctrl+C/Z cancel FAT ownership on the same xHCI; source unchanged')


if __name__ == '__main__':
    main()
