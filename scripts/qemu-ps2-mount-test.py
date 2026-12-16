#!/usr/bin/env python3
"""Check that mount returns to the shell and that i8042 input still works."""

import os
from pathlib import Path
import re
import subprocess
import time


ROOT = Path(__file__).resolve().parent.parent
PROMPT = b'vibra:/>'
READY = int(os.environ.get('BOOT_READY_TIMEOUT', '90'))
REPLY = int(os.environ.get('PS2_MOUNT_REPLY_TIMEOUT', '20'))
KEY_NAMES = {' ': 'spc', '\n': 'ret', '-': 'minus'}
BOOT_IMAGE = os.environ.get('PS2_MOUNT_IMAGE', 'build/hdd.img')


def run(case, log, debug):
    log.write_bytes(b'')
    debug.write_bytes(b'')
    args = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
            '-display', 'none', '-no-reboot', '-monitor', 'stdio', '-serial', f'file:{log}',
            '-debugcon', f'file:{debug}', '-global', 'isa-debugcon.iobase=0xe9',
            '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
            '-drive', f'file={BOOT_IMAGE},format=raw,snapshot=on']
    with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as vm:
        def monitor(command):
            vm.stdin.write(f'{command}\n'.encode())
            vm.stdin.flush()

        def send(text):
            start = log.stat().st_size
            for key in [*text, '\n']:
                monitor(f'sendkey {KEY_NAMES.get(key, key)} 35')
                time.sleep(0.07)
            return start

        def wait(stage, predicate, start=0, timeout=REPLY):
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                if vm.poll() is not None:
                    raise RuntimeError(f'{case}: QEMU exited during {stage}')
                output = log.read_bytes()[start:].replace(b'\r', b'')
                if predicate(output):
                    return output
                time.sleep(0.1)
            raise RuntimeError(f'{case}: no {stage}; see {log} and {debug}')

        try:
            wait('initial prompt', lambda out: PROMPT in out, timeout=READY)
            start = send('version')
            wait('version result and next prompt',
                 lambda out: PROMPT in out.partition(b'  Git state    : ')[2], start)
            start = send('mount')
            listing = wait('completed mount listing and next prompt',
                           lambda out: PROMPT in out.partition(b"pass 'rw' explicitly.\n")[2], start)
            for line in (b'Mounted filesystems:\n', b'/ -> ramfs', b'Available disk devices:\n'):
                if line not in listing:
                    raise RuntimeError(f'{case}: missing listing entry {line!r}')

            if case == 'aux-poll':
                # Simulate unavailable IRQ12 AND IRQ1, leaving IRQ0 running.
                # i8042 D3 places a mouse byte in the shared output buffer.
                # An AUX byte at its head must not starve the keyboard behind it.
                monitor('o /b 0xa1 0xff')
                monitor('o /b 0x21 0xfe')
                monitor('o /b 0x64 0xd3')
                monitor('o /b 0x60 0x08')
                time.sleep(0.3)

            heartbeat_count = debug.read_bytes().count(b'[HEARTBEAT]')
            start = send('echo after-mount')
            try:
                wait('PS/2 command result and next prompt after mount',
                     lambda out: re.search(rb'(?m)^after-mount\n' + PROMPT, out), start)
            except RuntimeError as error:
                if debug.read_bytes().count(b'[HEARTBEAT]') > heartbeat_count:
                    raise RuntimeError(f'{error}; shell idle heartbeat advanced after mount') from None
                raise
        finally:
            if vm.poll() is None:
                try:
                    monitor('quit')
                    vm.wait(timeout=5)
                except (BrokenPipeError, subprocess.TimeoutExpired):
                    vm.kill()


if __name__ == '__main__':
    os.chdir(ROOT)
    for case in ('normal', 'aux-poll'):
        log = Path(f'build/ps2-mount-{case}.log')
        debug = Path(f'build/ps2-mount-{case}-debugcon.log')
        run(case, log, debug)
        print(f'PASS {case}: version, mount completed, PS/2 input still accepted', flush=True)
