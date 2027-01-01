#!/usr/bin/env python3
"""Read-only verification of the self-contained debug boot payload.

The ESP must be sufficient to open the kernel through boot():/kernel.elf.
This checks image layout and does not establish firmware compatibility.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


ESP_TYPE = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
CHUNK_SIZE = 1024 * 1024


class ImageError(Exception):
    """The image does not satisfy the debug boot layout."""


def stream_digest(stream):
    digest = hashlib.sha256()
    length = 0
    while True:
        data = stream.read(CHUNK_SIZE)
        if not data:
            return length, digest.hexdigest()
        digest.update(data)
        length += len(data)


def file_digest(path):
    with Path(path).open("rb") as stream:
        return stream_digest(stream)


def command_digest(command):
    # Independent stderr storage prevents verbose errors blocking stdout.
    with tempfile.TemporaryFile() as errors:
        with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=errors) as process:
            result = stream_digest(process.stdout)
            status = process.wait()
        if status:
            errors.seek(0)
            message = errors.read(1024).decode("utf-8", errors="replace").strip()
            raise ImageError(f"cannot read {command[-1]} ({message})")
    return result


def validate_config(data):
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ImageError("Limine configuration is not UTF-8") from error
    paths = re.findall(r"^\s*kernel_path:\s*(.*?)\s*$", text, re.MULTILINE)
    commands = re.findall(r"^\s*cmdline:\s*(.*?)\s*$", text, re.MULTILINE)
    if paths != ["boot():/kernel.elf"]:
        raise ImageError("debug configuration must use kernel_path: boot():/kernel.elf")
    if len(commands) != 1 or commands[0].split().count("log=vibralog") != 1:
        raise ImageError("debug configuration must explicitly request log=vibralog once")
    if any(token.startswith("log=") and token != "log=vibralog"
           for token in commands[0].split()):
        raise ImageError("debug configuration contains conflicting log parameters")


def partition_table(image):
    result = subprocess.run(
        ["sfdisk", "--json", str(image)], check=False,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    if result.returncode:
        raise ImageError(f"cannot read GPT ({result.stderr.strip()})")
    try:
        table = json.loads(result.stdout)["partitiontable"]
        if (table["label"] != "gpt" or table["unit"] != "sectors"
                or table["sectorsize"] != 512):
            raise ImageError("debug image must have a GPT with 512-byte sectors")
        partitions = table["partitions"]
        image_size = image.stat().st_size
        for partition in partitions:
            start, size = partition["start"], partition["size"]
            if (type(start) is not int or type(size) is not int or start < 0
                    or size <= 0 or (start + size) * 512 > image_size):
                raise ImageError("partition extent is outside the image")
        return partitions
    except (KeyError, TypeError, ValueError) as error:
        raise ImageError("invalid sfdisk GPT report") from error


def fat32_label(image, partition):
    with image.open("rb") as stream:
        stream.seek(partition["start"] * 512)
        boot = stream.read(512)
    if boot[510:512] != b"\x55\xaa" or boot[82:90] != b"FAT32   ":
        return None
    return boot[71:82].decode("ascii", errors="replace").rstrip()


def check_fat_file(image, partition, name, expected):
    actual = command_digest([
        "mtype", "-i", f"{image}@@{partition['start'] * 512}", f"::/{name}",
    ])
    if actual != expected:
        raise ImageError(f"{partition.get('name', 'partition')}/{name} differs from the expected payload")


def check_image(image, kernel, config):
    image, kernel, config = (Path(value).resolve() for value in (image, kernel, config))
    for path in (image, kernel, config):
        if not path.is_file():
            raise ImageError(f"missing input file {path}")
    if config.stat().st_size > 16384:
        raise ImageError("unexpectedly large Limine configuration")
    validate_config(config.read_bytes())
    expected_kernel, expected_config = file_digest(kernel), file_digest(config)
    if expected_kernel[0] == 0:
        raise ImageError("expected kernel is empty")
    partitions = partition_table(image)
    esp = [part for part in partitions if part.get("type", "").lower() == ESP_TYPE]
    if len(esp) != 1:
        raise ImageError("debug image must contain exactly one EFI System Partition")
    if fat32_label(image, esp[0]) is None:
        raise ImageError("debug ESP must be FAT32")
    labels = [(part, fat32_label(image, part)) for part in partitions]
    for label in ("VIBRA", "VIBRALOG"):
        if sum(found == label for _, found in labels) != 1:
            raise ImageError(f"debug image must contain exactly one {label} FAT32 partition")
    kernel_part = next(part for part, label in labels if label == "VIBRA")
    for partition, config_name in ((esp[0], "limine/limine.conf"), (kernel_part, "limine.conf")):
        check_fat_file(image, partition, "kernel.elf", expected_kernel)
        check_fat_file(image, partition, config_name, expected_config)
    loader = command_digest([
        "mtype", "-i", f"{image}@@{esp[0]['start'] * 512}", "::/EFI/BOOT/BOOTX64.EFI",
    ])
    if loader[0] == 0:
        raise ImageError("ESP fallback loader is empty")

    with image.open("rb") as stream:
        stream.seek(16 * 2048)
        is_iso = stream.read(6) == b"\x01CD001"
    if is_iso:
        with tempfile.TemporaryDirectory(prefix="vibra-debug-layout-") as temporary:
            for name, expected in (("kernel.elf", expected_kernel),
                                   ("limine/limine.conf", expected_config),
                                   ("EFI/BOOT/BOOTX64.EFI", loader)):
                destination = Path(temporary) / Path(name).name
                result = subprocess.run(
                    ["xorriso", "-osirrox", "on", "-indev", str(image),
                     "-extract", f"/{name}", str(destination)],
                    stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
                )
                if result.returncode or not destination.is_file():
                    raise ImageError(f"cannot extract ISO /{name} ({result.stderr[-1024:].strip()})")
                if file_digest(destination) != expected:
                    raise ImageError(f"ISO /{name} differs from the expected payload")
    return is_iso


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", help="debug GPT image or hybrid ISO")
    parser.add_argument("kernel", help="expected kernel ELF")
    parser.add_argument("config", help="expected Limine debug configuration")
    arguments = parser.parse_args()
    os.environ["PATH"] = os.environ.get("PATH", "") + ":/usr/sbin:/sbin"
    try:
        is_iso = check_image(arguments.image, arguments.kernel, arguments.config)
    except (ImageError, OSError) as error:
        print(f"debug boot layout check failed: {error}", file=sys.stderr)
        return 1
    print(f"debug {'ISO' if is_iso else 'USB'} boot layout passed (self-contained FAT32 ESP)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
