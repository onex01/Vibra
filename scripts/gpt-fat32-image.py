#!/usr/bin/env python3
"""Create a GPT/FAT32 disk image on Linux without opening a named write target."""

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import errno
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys


SECTOR = 512
MIB = 1 << 20
ALIGN = MIB // SECTOR
GPT_TAIL = 33  # backup 128-entry array and header
MIN_VOLUME, MAX_IMAGE = 64, 32 * 1024  # MiB
TYPES = {
    "data": "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
    "esp": "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
}
TOOLS = ("sfdisk", "mkfs.fat", "fsck.fat")


class Refusal(ValueError):
    pass


def size_mib(text):
    match = re.fullmatch(r"([1-9][0-9]{0,4})(MiB|GiB)?", text)
    if not match:
        raise argparse.ArgumentTypeError("use whole MiB or GiB (e.g. 64MiB or 1GiB)")
    size = int(match[1]) * (1024 if match[2] == "GiB" else 1)
    if size > MAX_IMAGE:
        raise argparse.ArgumentTypeError("size exceeds 32 GiB")
    return size


@dataclass(frozen=True)
class Volume:
    label: str
    start: int
    sectors: int
    kind: str


def volume_spec(text):
    label, sep, rest = text.partition(":")
    size, _, kind = rest.partition(":")
    if not sep or not re.fullmatch(r"[A-Z0-9][A-Z0-9_-]{0,10}", label):
        raise argparse.ArgumentTypeError("use LABEL:SIZE[:data|esp], with a 1–11 character uppercase FAT label")
    if ":" in rest and kind not in TYPES:
        raise argparse.ArgumentTypeError("partition type must be data or esp")
    mib = size_mib(size)
    if mib < MIN_VOLUME:
        raise argparse.ArgumentTypeError(f"a FAT32 volume needs at least {MIN_VOLUME} MiB")
    return label, mib, kind or "data"


def plan(size, specs):
    if not 1 <= len(specs) <= 128:
        raise Refusal("specify 1–128 partitions with --partition")
    if len({label for label, _, _ in specs}) != len(specs):
        raise Refusal("volume labels must be unique")
    next_lba = ALIGN
    volumes = []
    for label, mib, kind in specs:
        volumes.append(Volume(label, next_lba, mib * ALIGN, kind))
        next_lba += mib * ALIGN
    minimum = (next_lba + GPT_TAIL + ALIGN - 1) // ALIGN
    size = minimum if size is None else size
    if size > MAX_IMAGE:
        raise Refusal("layout exceeds the 32 GiB image limit")
    if size < minimum:
        raise Refusal(f"image needs at least {minimum} MiB including GPT space")
    return size, volumes


def check_tools():
    if sys.platform != "linux" or sys.version_info < (3, 10):
        raise Refusal("Linux and Python 3.10+ are required")
    if not hasattr(os, "O_TMPFILE") or not os.path.isdir("/proc/self/fd"):
        raise Refusal("safe creation requires O_TMPFILE and /proc/self/fd")
    paths = {name: shutil.which(name) for name in TOOLS}
    missing = [name for name, path in paths.items() if path is None]
    if missing:
        raise Refusal(f"missing Linux tools: {', '.join(missing)} (install fdisk/util-linux and dosfstools)")
    return {name: os.path.abspath(path) for name, path in paths.items()}


@contextmanager
def destination(path):
    # Walk one component at a time, never resolving a symlink or reopening a
    # checked directory by name. The final name is always just one component.
    parts = path.split("/")
    name = parts.pop()
    if name in ("", ".", "..") or ".." in parts:
        raise Refusal("output must name a new file without '..' or a trailing slash")
    flags = os.O_PATH | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open("/" if path.startswith("/") else ".", flags)
    try:
        for part in parts:
            if part not in ("", "."):
                try:
                    child = os.open(part, flags, dir_fd=parent)
                except OSError as exc:
                    raise Refusal(f"cannot open output directory component {part!r} without following symlinks: {exc.strerror}") from exc
                os.close(parent)
                parent = child
        try:
            os.stat(name, dir_fd=parent, follow_symlinks=False)
        except FileNotFoundError:
            pass
        else:
            raise Refusal(f"output already exists: {path!r}; overwrite is forbidden")
        yield parent, name
    finally:
        os.close(parent)


def fd_path(fd):
    return f"/proc/self/fd/{fd}"


@contextmanager
def anonymous_file(parent, size):
    try:
        fd = os.open(".", os.O_TMPFILE | os.O_RDWR, 0o600, dir_fd=parent)
    except OSError as exc:
        raise Refusal(f"cannot create an anonymous regular file (O_TMPFILE): {exc.strerror}") from exc
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 0
                or not os.path.samestat(info, os.stat(fd_path(fd)))):
            raise Refusal("cannot verify anonymous regular file through /proc/self/fd")
        os.ftruncate(fd, size)
        yield fd
    finally:
        os.close(fd)


def run(tool, fd, *args, script=None):
    result = subprocess.run(
        [tool, *args, fd_path(fd)], pass_fds=(fd,),
        input=script or "",
        capture_output=True, text=True, errors="replace", env={**os.environ, "LC_ALL": "C"},
    )
    if result.returncode:
        detail = (result.stderr.strip() or result.stdout.strip() or "no diagnostics")
        raise Refusal(f"{os.path.basename(tool)} failed ({result.returncode}): {detail}")
    return result.stdout


def write_gpt(tools, fd, size, volumes):
    script = "label: gpt\nunit: sectors\nfirst-lba: 2048\n\n"
    for volume in volumes:
        script += (f"start={volume.start}, size={volume.sectors}, "
                   f'type={TYPES[volume.kind]}, name="{volume.label}"\n')
    sfdisk = tools["sfdisk"]
    run(sfdisk, fd, "--quiet", "--no-reread", "--no-tell-kernel",
        "--wipe", "never", "--wipe-partitions", "never", script=script)
    run(sfdisk, fd, "--verify")
    try:
        table = json.loads(run(sfdisk, fd, "--json"))["partitiontable"]
        expected = [(v.start, v.sectors, TYPES[v.kind], v.label) for v in volumes]
        actual = [(p["start"], p["size"], p["type"].upper(), p["name"]) for p in table["partitions"]]
        if (table["label"], table["unit"], table["sectorsize"], table["firstlba"], table["lastlba"], actual) == (
                "gpt", "sectors", SECTOR, ALIGN, size * ALIGN - GPT_TAIL - 1, expected):
            return
    except (ValueError, KeyError, TypeError, AttributeError) as exc:
        raise Refusal("cannot verify GPT layout returned by sfdisk") from exc
    raise Refusal("sfdisk GPT layout differs from the plan")


def verify_volume(fd, volume):
    bpb = os.pread(fd, SECTOR, 0)
    if (os.fstat(fd).st_size != volume.sectors * SECTOR or len(bpb) != SECTOR
            or bpb[510:512] != b"\x55\xaa" or bpb[82:90] != b"FAT32   "
            or struct.unpack_from("<H", bpb, 11)[0] != SECTOR
            or struct.unpack_from("<II", bpb, 28) != (volume.start, volume.sectors)
            or bpb[71:82] != volume.label.encode("ascii").ljust(11)):
        raise Refusal(f"FAT32 geometry or label differs from the plan for {volume.label}")


def copy_volume(source, dest, volume):
    # Copy only allocated extents from the freshly formatted sparse file. All
    # offsets stay inside the planned partition, including the last short read.
    end = volume.sectors * SECTOR
    offset = 0
    while offset < end:
        try:
            offset = os.lseek(source, offset, os.SEEK_DATA)
        except OSError as exc:
            if exc.errno == errno.ENXIO:
                break
            raise
        stop = min(os.lseek(source, offset, os.SEEK_HOLE), end)
        if stop <= offset:
            raise Refusal(f"invalid extent copying FAT32 volume {volume.label}")
        while offset < stop:
            block = os.pread(source, min(MIB, stop - offset), offset)
            if not block or os.pwrite(dest, block, volume.start * SECTOR + offset) != len(block):
                raise Refusal(f"short I/O copying FAT32 volume {volume.label}")
            offset += len(block)


def create(parent, name, tools, size, volumes):
    with anonymous_file(parent, size * MIB) as image:
        write_gpt(tools, image, size, volumes)
        for volume in volumes:
            with anonymous_file(parent, volume.sectors * SECTOR) as fs:
                run(tools["mkfs.fat"], fs, "-F", "32", "-S", str(SECTOR),
                    "-h", str(volume.start), "-n", volume.label)
                verify_volume(fs, volume)
                run(tools["fsck.fat"], fs, "-n")
                copy_volume(fs, image, volume)
        os.fsync(image)
        # linkat follows the kernel's fd link as source and never replaces or
        # follows the destination. The early existence check is for diagnostics.
        try:
            os.link(fd_path(image), name, dst_dir_fd=parent, follow_symlinks=True)
        except FileExistsError as exc:
            raise Refusal("output appeared during creation; overwrite is forbidden") from exc
        except OSError as exc:
            raise Refusal(f"cannot publish image atomically: {exc.strerror}") from exc


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=(
        "Example: %(prog)s --partition BOOT:64MiB:esp --partition DATA:128MiB disk.img"))
    parser.add_argument("output", nargs="?", help="new image path (parent directory must exist)")
    parser.add_argument("--partition", "-p", action="append", default=[], type=volume_spec,
                        metavar="LABEL:SIZE[:TYPE]", help="add a FAT32 partition (type: data [default] or esp)")
    parser.add_argument("--size", type=size_mib, metavar="SIZE",
                        help="total image size in MiB or GiB (default: minimum that fits)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="check inputs and print the layout without writing")
    mode.add_argument("--check-tools", action="store_true", help="check host dependencies without an output path")
    args = parser.parse_args()
    if args.check_tools and (args.output is not None or args.partition or args.size is not None):
        parser.error("--check-tools does not take image or partition arguments")
    if not args.check_tools and (args.output is None or not args.partition):
        parser.error("creation and --dry-run require an output path and at least one --partition")
    try:
        tools = check_tools()
        if args.check_tools:
            for name, path in tools.items():
                print(f"{name}: {path}")
            return 0
        size, volumes = plan(args.size, args.partition)
        with destination(args.output) as (parent, name):
            print(f"{'Dry run: ' if args.dry_run else ''}GPT image {args.output!r}: {size} MiB, {SECTOR}-byte sectors", flush=True)
            for i, volume in enumerate(volumes, 1):
                print(f"  {i:3d}  {volume.label:<11}  FAT32 {volume.kind:4}  "
                      f"{volume.sectors // ALIGN:5d} MiB  LBA {volume.start}–{volume.start + volume.sectors - 1}", flush=True)
            if not args.dry_run:
                create(parent, name, tools, size, volumes)
        if not args.dry_run:
            print(f"Created {args.output!r}")
        return 0
    except (OSError, Refusal) as exc:
        print(f"Refused: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("Interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
