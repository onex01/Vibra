"""Use fresh USB images to check slot reuse and block-layer hotplug via QEMU."""

import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import time


PROMPT = b'vibra:/>'
KEYS = {' ': 'spc', '/': 'slash', '.': 'dot', '-': 'minus', '\n': 'ret'}


def make_disk(path, name, text):
    # Two partitions ensure the allocator sees more entries than devices.
    part_size = 131072
    starts = (2048, 2048 + part_size)
    mbr = bytearray(512)
    mbr[510:] = b'\x55\xaa'
    for i, start in enumerate(starts):
        struct.pack_into('<B3xB3xII', mbr, 446 + 16 * i, 0, 0x0c, start, part_size)
    with path.open('wb') as image:
        image.write(mbr)
        image.truncate((starts[-1] + part_size) * 512)
    for i, start in enumerate(starts, 1):
        volume = path.with_suffix('.fat')
        with volume.open('wb') as image:
            image.truncate(part_size * 512)
        subprocess.run(['mkfs.fat', '-F', '32', '-n', f'{name}{i}', volume],
                       check=True, stdout=subprocess.DEVNULL)
        with path.open('r+b') as image, volume.open('rb') as source:
            image.seek(start * 512)
            shutil.copyfileobj(source, image)
        volume.unlink()
    partition = f'{path}@@{starts[0] * 512}'
    subprocess.run(['mcopy', '-i', partition, '-', '::/PROBE.TXT'], input=text + b'\n', check=True)


def main():
    os.chdir(Path(__file__).resolve().parent.parent)
    build = Path('build')
    serial = build / 'qemu-usb-cycle.log'
    trace = build / 'qemu-usb-cycle-trace.log'
    stderr = build / 'qemu-usb-cycle-stderr.log'
    status = build / 'usb-cycle-test-status.txt'
    for log in (serial, trace, stderr, status):
        log.unlink(missing_ok=True)
    status.write_text('FAIL\n')
    boot_timeout = int(os.environ.get('BOOT_READY_TIMEOUT', '90'))
    timeout = int(os.environ.get('USB_CYCLE_TEST_TIMEOUT', '180'))

    with tempfile.TemporaryDirectory(dir=build) as directory:
        temp = Path(directory)
        boot = temp / 'boot.img'
        shutil.copyfile(build / 'hdd.img', boot)
        events = temp / 'events'
        events.write_text('usb_xhci_slot_enable\nusb_xhci_slot_disable\n')
        disks = {
            'first': (b'FIRST', b'first USB disk canary'),
            'stable': (b'STABLE', b'stable USB disk canary'),
            'back': (b'BACK', b'replacement USB disk canary'),
        }
        args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
                '-display', 'none', '-no-reboot', '-serial', f'file:{serial}', '-monitor', 'stdio',
                '-trace', f'events={events},file={trace}',
                '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
                '-drive', f'file={boot},format=raw,snapshot=on',
                '-device', 'nec-usb-xhci,id=xhci']
        for key, (label, text) in disks.items():
            disk = temp / f'{key}.img'
            make_disk(disk, label.decode(), text)
            args += ['-drive', f'if=none,id={key},file={disk},format=raw,snapshot=on']
        args += ['-device', 'usb-storage,bus=xhci.0,port=1,drive=first,id=firstusb',
                 '-device', 'usb-storage,bus=xhci.0,port=2,drive=stable,id=stableusb']

        with stderr.open('wb') as errors, subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=errors, bufsize=0,
        ) as qemu:
            deadline = time.monotonic() + timeout

            def wait(stage, start, predicate, limit=deadline):
                while time.monotonic() < limit:
                    log = serial.read_bytes() if serial.exists() else b''
                    if qemu.poll() is not None or any(marker in log for marker in (b'PANIC', b'[FATAL]', b'FAIL-STOP')):
                        raise RuntimeError(f'{stage}: guest failed')
                    if predicate(log[start:]):
                        return log[start:]
                    time.sleep(0.1)
                raise RuntimeError(f'{stage}: no expected output in {serial}')

            def monitor(command):
                qemu.stdin.write(command.encode() + b'\n')

            def shell(command, result):
                start = serial.stat().st_size
                for char in command + '\n':
                    monitor(f'sendkey {KEYS.get(char, char)} 30')
                    time.sleep(0.045)
                return wait(command, start, lambda data: PROMPT in data.partition(result)[2])

            def names(*expected):
                output = shell('disks', b'Mount: mount')
                actual = set(re.findall(rb'(?m)^(sd\w+)\s+(?:disk|partition)\s+', output))
                if actual != set(expected):
                    raise RuntimeError(f'disks: expected {expected}, got {sorted(actual)}')

            try:
                wait('boot', 0, lambda data: PROMPT in data, min(deadline, time.monotonic() + boot_timeout))
                names(b'sda', b'sdb', b'sdb1', b'sdb2', b'sdc', b'sdc1', b'sdc2')
                shell('mount /mnt auto sdb1 rw', b'OK (fat32, rw)')
                shell('mount /stable auto sdc1', b'OK (fat32, ro)')
                shell('cat /mnt/probe.txt', disks['first'][1])
                shell('cat /stable/probe.txt', disks['stable'][1])

                start = serial.stat().st_size
                trace_start = trace.stat().st_size
                monitor('device_del firstusb')
                wait('remove', start, lambda data: b'block devices refreshed (-3, +0)' in data)
                names(b'sda', b'sdc', b'sdc1', b'sdc2')
                shell('cat /mnt/probe.txt', b'cat: /mnt/probe.txt: I/O error')
                shell('cat /stable/probe.txt', disks['stable'][1])

                start = serial.stat().st_size
                monitor('device_add usb-storage,bus=xhci.0,port=1,drive=back,id=backusb')
                wait('replace', start, lambda data: b'block devices refreshed (-0, +3)' in data)
                shell('diag usb retry', b'xHCI counter(s) cleared')
                names(b'sda', b'sdb', b'sdb1', b'sdb2', b'sdc', b'sdc1', b'sdc2')
                shell('cat /mnt/probe.txt', b'cat: /mnt/probe.txt: I/O error')
                output = shell('umount /mnt', b'umount: /mnt: I/O error')
                if b'Unmounted /mnt' in output:
                    raise RuntimeError('plain umount forgot an unsynced mount')
                shell('cat /mnt/probe.txt', b'cat: /mnt/probe.txt: I/O error')
                output = shell('umount -f /mnt', b'Unmounted /mnt')
                if b'detached without sync (I/O error); data may be lost' not in output:
                    raise RuntimeError('forced detach did not warn about data loss')
                shell('mount /mnt auto sdb1', b'OK (fat32, ro)')
                shell('cat /mnt/probe.txt', disks['back'][1])
                shell('cat /stable/probe.txt', disks['stable'][1])
                monitor('quit')
                if qemu.wait(timeout=10) != 0:
                    raise RuntimeError(f'QEMU exit {qemu.returncode}')
            finally:
                if qemu.poll() is None:
                    qemu.kill()

    events = trace.read_bytes()[trace_start:].decode()
    disabled = re.search(r'usb_xhci_slot_disable\b.*?slotid\s+(\d+)', events)
    if disabled is None or not re.search(rf'usb_xhci_slot_enable\b.*?slotid\s+{disabled[1]}\b', events[disabled.end():]):
        raise RuntimeError(f'missing Disable Slot and subsequent reuse of that slot in {trace}')
    message = 'PASS: xHCI slot reuse, stale RW mount retained until warned forced detach, stable disk names and data'
    status.write_text(message + '\n')
    print(message)


if __name__ == '__main__':
    main()
