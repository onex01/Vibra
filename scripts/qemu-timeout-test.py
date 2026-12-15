"""Пустой xHCI до включения IRQ, без HPET и invariant TSC."""
import os
from pathlib import Path
import subprocess
import time

os.chdir(Path(__file__).resolve().parent.parent)
serial = Path('build/qemu-timeout.log')
debug = Path('build/qemu-timeout-debugcon.log')
for path in (serial, debug):
    path.write_bytes(b'')

markers = [b'[BOOT] Step 5.5', b'[TIMER] No early clock', b'[BOOT] Step 7:',
           b'[AHCI] Port 0: ATA (', b'[xHCI] no port reports a device',
           b'[BOOT] Step 9:', b'[TIMER] Clock source: PIT IRQ', b'vibra:/>']
args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35,hpet=off',
        '-cpu', 'qemu64,-invtsc', '-m', '256M', '-display', 'none', '-no-reboot',
        '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
        '-drive', 'file=build/hdd.img,format=raw,snapshot=on',
        '-device', 'nec-usb-xhci,id=xhci', '-serial', f'file:{serial}',
        '-debugcon', f'file:{debug}', '-global', 'isa-debugcon.iobase=0xe9',
        '-monitor', 'stdio']
deadline = time.monotonic() + int(os.getenv('BOOT_READY_TIMEOUT', '90'))
with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as guest:
    try:
        while time.monotonic() < deadline:
            log = serial.read_bytes()
            if guest.poll() is not None or b'PANIC' in log or b'FATAL' in log:
                raise SystemExit(f'Guest failed: see {serial}')
            if b'[HEARTBEAT]' in debug.read_bytes():
                for marker in markers:
                    _, found, log = log.partition(marker)
                    if not found:
                        raise SystemExit(f'Missing or out of order: {marker!r} in {serial}')
                guest.communicate(b'quit\n', timeout=10)
                if guest.returncode != 0:
                    raise SystemExit(f'QEMU exit {guest.returncode}')
                print('PASS: SATA, empty xHCI, PIT IRQ, shell and heartbeat without HPET')
                break
            time.sleep(0.2)
        else:
            raise SystemExit(f'Boot timed out: see {serial} and {debug}')
    finally:
        if guest.poll() is None:
            guest.kill()
