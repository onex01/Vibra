#!/usr/bin/env python3
"""Probe an exact hybrid ISO as a 3.75 GiB USB stick, with read-only CLI tests."""
import argparse
import binascii
import hashlib
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
os.environ['PATH'] = os.environ.get('PATH', '') + ':/usr/sbin:/sbin'
USB_SECTORS = 7_864_320
USB_BYTES = USB_SECTORS * 512
PROMPT = b'vibra:/>'
ANSI = re.compile(rb'\x1b\[[0-?]*[ -/]*[@-~]')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').digest()


def clean(data):
    return ANSI.sub(b'', data).replace(b'\r', b'')


def checked_header(header):
    assert header[:8] == b'EFI PART', 'input is not a GPT hybrid image'
    size, stored = struct.unpack_from('<II', header, 12)
    assert 92 <= size <= 512, 'unsupported GPT header size'
    raw = bytearray(header[:size])
    raw[16:20] = b'\0' * 4
    assert binascii.crc32(raw) == stored, 'invalid input GPT header CRC'
    return struct.unpack_from('<QQQQ', header, 24)


def partitions(image):
    """Derive GPT indices and FAT labels from this exact input artifact."""
    result = []
    with image.open('rb') as stream:
        stream.seek(512)
        primary = stream.read(512)
        current, alternate, first_usable, last_usable = checked_header(primary)
        assert current == 1 and alternate * 512 < image.stat().st_size
        table_lba, count, width, stored_crc = struct.unpack_from('<QIII', primary, 72)
        assert 0 < count <= 1024 and 128 <= width <= 4096 and width & (width - 1) == 0
        stream.seek(table_lba * 512)
        table = stream.read(count * width)
        assert len(table) == count * width and binascii.crc32(table) == stored_crc
        stream.seek(alternate * 512)
        backup = stream.read(512)
        assert checked_header(backup) == (alternate, 1, first_usable, last_usable)
        assert backup[56:72] == primary[56:72]
        mirror_lba, mirror_count, mirror_width, mirror_crc = struct.unpack_from('<QIII', backup, 72)
        assert (mirror_count, mirror_width, mirror_crc) == (count, width, stored_crc)
        stream.seek(mirror_lba * 512)
        assert stream.read(count * width) == table, 'input GPT arrays differ'
        for index in range(count):
            entry = table[index * width:(index + 1) * width]
            if entry[:16] == b'\0' * 16:
                continue
            first, last = struct.unpack_from('<QQ', entry, 32)
            assert first_usable <= first <= last <= last_usable
            stream.seek(first * 512)
            bpb = stream.read(512)
            label = bpb[71:82].decode('ascii', errors='replace').strip()
            if bpb[510:512] == b'\x55\xaa' and label in ('VIBRA', 'VIBRALOG'):
                result.append({'index': index + 1, 'start': first, 'sectors': last - first + 1,
                               'label': label})
    assert sorted(part['label'] for part in result) == ['VIBRA', 'VIBRALOG'], 'expected one VIBRA and one VIBRALOG FAT32 partition'
    return result


def extract_partition(source, target, part):
    with source.open('rb') as stream, target.open('xb') as output:
        stream.seek(part['start'] * 512)
        remaining = part['sectors'] * 512
        while remaining:
            chunk = stream.read(min(remaining, 1024 * 1024))
            assert chunk, 'truncated partition extraction'
            output.write(chunk)
            remaining -= len(chunk)


def boot_disk(work, kernel):
    disk = work / 'boot-fat.img'
    with disk.open('xb') as stream:
        stream.truncate(64 * 1024 * 1024)
    config = work / 'limine.conf'
    config.write_text('timeout: 0\ngraphics: yes\n\n/Vibra\n    protocol: limine\n'
                      '    kernel_path: boot():/kernel.elf\n    cmdline: log=ram\n')
    subprocess.run(['mkfs.fat', '-F', '32', '-n', 'VIBRAPROBE', disk], check=True,
                   stdout=subprocess.DEVNULL)
    subprocess.run(['mmd', '-i', disk, '::/EFI', '::/EFI/BOOT', '::/limine'], check=True)
    for source, target in [(ROOT / 'limine-bin/BOOTX64.EFI', 'EFI/BOOT/BOOTX64.EFI'),
                           (kernel, 'kernel.elf'), (config, 'limine/limine.conf')]:
        subprocess.run(['mcopy', '-i', disk, source, '::/' + target], check=True)
    return disk


def stop(guest):
    if guest.poll() is not None:
        return
    guest.terminate()
    try:
        guest.wait(timeout=10)
    except subprocess.TimeoutExpired:
        guest.kill()
        guest.wait(timeout=5)


def verify(source, kernel, parts, corrupt, source_hash):
    scenario = 'bad-primary-gpt-crc' if corrupt else 'valid-hybrid'
    with tempfile.TemporaryDirectory(prefix='vibra-hybrid-usb-') as tmp:
        work = Path(tmp)
        sata = boot_disk(work, kernel)
        usb, log = work / 'usb.img', work / 'serial.log'
        subprocess.run(['cp', '--sparse=always', '--reflink=auto', '--', source, usb], check=True)
        with usb.open('r+b') as stream:
            stream.truncate(USB_BYTES)
            if corrupt:
                stream.seek(512 + 16)
                value = stream.read(1)
                assert len(value) == 1
                stream.seek(512 + 16)
                stream.write(bytes((value[0] ^ 1,)))
        before = (digest(sata), digest(usb))
        vibra = next(part for part in parts if part['label'] == 'VIBRA')
        expected_config = clean(subprocess.check_output([
            'mtype', '-i', f'{source}@@{vibra["start"] * 512}', '::/limine.conf']))
        assert expected_config.strip(), 'empty VIBRA limine.conf'
        argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-M', 'q35', '-m', '512M',
                '-cpu', 'max', '-display', 'none', '-serial', 'stdio', '-monitor', 'none',
                '-nic', 'none', '-no-reboot', '-drive',
                f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
                '-drive', f'file={sata},format=raw,if=none,id=boot', '-device',
                'ide-hd,drive=boot,bus=ide.0,bootindex=1', '-device', 'qemu-xhci,id=x',
                '-drive', f'file={usb},format=raw,if=none,id=stick', '-device',
                'usb-storage,drive=stick,bus=x.0,bootindex=2']
        with log.open('wb') as output, subprocess.Popen(argv, stdin=subprocess.PIPE,
                                                        stdout=output, stderr=output) as guest:
            def wait(marker, offset=0, seconds=80):
                deadline = time.monotonic() + seconds
                while guest.poll() is None and time.monotonic() < deadline:
                    data = clean(log.read_bytes()[offset:])
                    found = data.find(marker)
                    if found >= 0:
                        return data, found
                    if b'KERNEL PANIC' in data or b'PAGE FAULT' in data:
                        break
                    time.sleep(0.03)
                raise RuntimeError(f'{scenario} missing console result {marker!r}')

            def command(text, marker):
                offset = log.stat().st_size
                for value in (text + '\r').encode():
                    guest.stdin.write(bytes((value,)))
                    guest.stdin.flush()
                    time.sleep(0.025)
                data, found = wait(marker, offset)
                # Prompt must follow the actual output marker, not command echo.
                deadline = time.monotonic() + 80
                while time.monotonic() < deadline and guest.poll() is None:
                    data = clean(log.read_bytes()[offset:])
                    end = data.find(PROMPT, found + len(marker))
                    if end >= 0:
                        return data[:end]
                    time.sleep(0.03)
                raise RuntimeError(f'{scenario} command did not return prompt {text!r}')

            try:
                wait(PROMPT)
                listing = command('disks -v', b'NAME      TYPE')
                assert re.search(rb'^sda\s+disk\s', listing, re.M), 'SATA fixture missing'
                if corrupt:
                    assert not re.search(rb'^sdb(?:[0-9]+)?\s', listing, re.M), 'invalid GPT exposed a usable USB window'
                    diagnostic = command('diag usb', b'[boot log sink]')
                    assert re.search(rb'connection [0-9]+: not registered\b', diagnostic)
                    assert b'last registration failure: partition table (InvalidPath)' in diagnostic
                    matches = command('log find [BLK]', b'[BOOT LOG MATCHES]')
                    assert b'[BLK] sdb: USB partition table failed (InvalidPath)' in matches
                else:
                    assert re.search(rb'^sdb\s+disk\s', listing, re.M), 'USB disk missing'
                    assert f'sectors: {USB_SECTORS}'.encode() in listing, 'USB geometry differs from T450'
                    for part in parts:
                        pattern = fr'^sdb{part["index"]}\s+partition\s+.*\bfat32\b'.encode()
                        assert re.search(pattern, listing, re.M), f'{part["label"]} GPT index not published'
                    diagnostic = command('diag usb', b'[boot log sink]')
                    assert re.search(rb'connection [0-9]+: sdb\b', diagnostic)
                    assert b'not registered' not in diagnostic
                    command(f'mount /usb fat32 sdb{vibra["index"]} ro', b'OK (fat32, ro)')
                    content = command('cat /usb/limine.conf', expected_config.strip())
                    assert expected_config.strip() in content, 'cat changed the exact embedded configuration'
                    command('umount /usb', b'Unmounted /usb')
                matches = command('log find kernel.text', b'[BOOT LOG MATCHES]')
                body = matches.split(b'[BOOT LOG MATCHES]', 1)[1]
                count = re.search(rb'\n([0-9]+) matching lines\s*$', body)
                assert b'kernel.text' in body and count and int(count[1]) > 0
                none = command('log find vibra-no-match-8e483-probe', b'[BOOT LOG MATCHES]')
                assert none.split(b'[BOOT LOG MATCHES]', 1)[1].strip() == b'0 matching lines'
                for value in b'reboot\r':
                    guest.stdin.write(bytes((value,)))
                    guest.stdin.flush()
                    time.sleep(0.025)
                assert guest.wait(timeout=20) == 0, 'abnormal guest reboot'
            except Exception:
                print(log.read_text(errors='replace')[-14000:], flush=True)
                raise
            finally:
                stop(guest)
                assert (digest(sata), digest(usb)) == before, 'guest changed a writable fixture'
                assert digest(source) == source_hash, 'source ISO changed'
                subprocess.run(['fsck.fat', '-n', sata], check=True, stdout=subprocess.DEVNULL)
                for part in parts:
                    extracted = work / f'{part["label"]}.fat'
                    extract_partition(usb, extracted, part)
                    subprocess.run(['fsck.fat', '-n', extracted], check=True, stdout=subprocess.DEVNULL)
        print(f'{scenario} PASS exact ISO on {USB_SECTORS} sectors, actual CLI results, '
              'RAM logging, unchanged SATA/USB/source SHA256 and FAT checks', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('iso', type=Path, help='existing hybrid debug ISO, never modified')
    parser.add_argument('--kernel', type=Path,
                        default=ROOT / 'target/x86_64-unknown-none/release/vibra',
                        help='current ELF built with SERIAL_DEBUG=1')
    args = parser.parse_args()
    source, kernel = args.iso.resolve(), args.kernel.resolve()
    assert source.is_file() and kernel.is_file(), 'supply regular ISO and kernel files'
    assert 1024 < source.stat().st_size <= USB_BYTES, 'ISO does not fit T450 USB geometry'
    for tool in ['cp', 'mkfs.fat', 'mmd', 'mcopy', 'mtype', 'fsck.fat', os.environ.get('QEMU', 'qemu-system-x86_64')]:
        assert shutil.which(tool), f'missing tool {tool}'
    parts, before = partitions(source), digest(source)
    print('input ISO SHA256', before.hex(), 'partitions', parts, flush=True)
    for corrupt in (False, True):
        verify(source, kernel, parts, corrupt, before)


if __name__ == '__main__':
    main()
