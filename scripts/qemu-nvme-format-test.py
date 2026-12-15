#!/usr/bin/env python3
"""Reject unsupported Identify Namespace formats before I/O queue creation."""

import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import time


def run_case(build, name, block_size, metadata, extended):
    serial = build / f'qemu-nvme-format-{name}.log'
    monitor = build / f'qemu-nvme-format-{name}-monitor.log'
    trace = build / f'qemu-nvme-format-{name}-trace.log'
    serial.write_bytes(b'')
    trace.write_bytes(b'')
    with tempfile.TemporaryDirectory(dir=build) as tmp:
        boot = Path(tmp) / 'boot.img'
        shutil.copyfile(build / 'hdd.img', boot)
        image = Path(tmp) / 'namespace.img'
        events = Path(tmp) / 'events'
        events.write_text('pci_nvme_mmio_start_success\npci_nvme_admin_cmd\npci_nvme_io_cmd\n')
        with image.open('xb') as f:
            f.truncate(64 * 1024 * 1024)
        # Virtio is deliberately absent; the only NVMe namespace is under test.
        args = [os.getenv('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '256M',
                '-boot', 'strict=on',
                '-display', 'none', '-no-reboot', '-monitor', 'stdio',
                '-serial', f'file:{serial}', '-trace', f'events={events},file={trace}',
                '-drive', 'if=pflash,format=raw,file=OVMF.fd,readonly=on',
                '-drive', f'if=none,id=bootdisk,file={boot},format=raw,snapshot=on',
                '-device', 'ide-hd,bus=ide.0,drive=bootdisk,bootindex=1',
                '-drive', f'if=none,id=testdata,format=raw,file={image},snapshot=on',
                '-device', 'nvme,id=testnvme,serial=FORMATTEST',
                '-device', f'nvme-ns,bus=testnvme,drive=testdata,nsid=1,logical_block_size={block_size},'
                           f'physical_block_size={block_size},ms={metadata},mset={extended}']
        with monitor.open('wb') as output, sp.Popen(
            args, stdin=sp.PIPE, stdout=output, stderr=sp.STDOUT,
        ) as guest:
            try:
                deadline = time.monotonic() + int(os.getenv('BOOT_READY_TIMEOUT', '90'))
                while guest.poll() is None and time.monotonic() < deadline:
                    log = serial.read_bytes()
                    if b'PANIC' in log or b'[FATAL]' in log:
                        break
                    if b'vibra:/>' in log:
                        assert b'Namespace 1 unavailable or unsupported format' in log, serial
                        assert b'I/O queues created' not in log and b'[NVMe, ' not in log, serial
                        guest.stdin.write(b'quit\n')
                        guest.stdin.flush()
                        assert guest.wait(timeout=10) == 0, monitor
                        # OVMF may probe the namespace. The final CC.EN and
                        # Identify belong to Vibra, after its controller reset.
                        _, started, kernel = trace.read_bytes().rpartition(b'pci_nvme_mmio_start_success')
                        assert started and b'pci_nvme_admin_cmd' in kernel, trace
                        assert b'pci_nvme_io_cmd' not in kernel, trace
                        print(f'PASS: rejected NVMe namespace {name} before I/O', flush=True)
                        return
                    time.sleep(0.05)
                raise RuntimeError(f'{name}: did not boot safely; see {serial} and {monitor}')
            finally:
                if guest.poll() is None:
                    guest.kill()


if __name__ == '__main__':
    os.chdir(Path(__file__).resolve().parent.parent)
    for case in [('separate-metadata', 512, 8, 0), ('extended-lba', 4096, 8, 1), ('large-lba', 8192, 0, 0)]:
        run_case(Path('build'), *case)
