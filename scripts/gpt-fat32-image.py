#!/usr/bin/env python3
"""Create a new GPT image with FAT32 and/or exFAT volumes on Linux."""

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
FILESYSTEMS = {"fat32": ("mkfs.fat", "fsck.fat"), "exfat": ("mkfs.exfat", "fsck.exfat")}


class Refusal(ValueError):
    pass


class DurabilityUnknown(RuntimeError):
    pass


@dataclass
class Publication:
    durable: bool = False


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
    filesystem: str


def volume_spec(text):
    fields = text.split(":")
    label = fields[0]
    if not 2 <= len(fields) <= 4 or not re.fullmatch(r"[A-Z0-9][A-Z0-9_-]{0,10}", label):
        raise argparse.ArgumentTypeError("use LABEL:SIZE[:TYPE[:FS]], with a 1–11 character uppercase FAT label")
    _, size, *options = fields
    kind, filesystem = "data", "fat32"
    if len(options) == 1 and options[0] in FILESYSTEMS:
        filesystem, = options
    elif options:
        kind = options[0]
        if kind not in TYPES:
            raise argparse.ArgumentTypeError("partition type must be data or esp")
        if len(options) == 2:
            filesystem = options[1]
    if filesystem not in FILESYSTEMS:
        raise argparse.ArgumentTypeError("filesystem must be fat32 or exfat")
    if kind == "esp" and filesystem != "fat32":
        raise argparse.ArgumentTypeError("ESP must use FAT32; exFAT is only supported for data partitions")
    mib = size_mib(size)
    if mib < MIN_VOLUME:
        raise argparse.ArgumentTypeError(f"a volume needs at least {MIN_VOLUME} MiB")
    return label, mib, kind, filesystem


def plan(size, specs):
    if not 1 <= len(specs) <= 128:
        raise Refusal("specify 1–128 partitions with --partition")
    if len({spec[0] for spec in specs}) != len(specs):
        raise Refusal("volume labels must be unique")
    next_lba = ALIGN
    volumes = []
    for label, mib, kind, filesystem in specs:
        volumes.append(Volume(label, next_lba, mib * ALIGN, kind, filesystem))
        next_lba += mib * ALIGN
    minimum = (next_lba + GPT_TAIL + ALIGN - 1) // ALIGN
    size = minimum if size is None else size
    if size > MAX_IMAGE:
        raise Refusal("layout exceeds the 32 GiB image limit")
    if size < minimum:
        raise Refusal(f"image needs at least {minimum} MiB including GPT space")
    return size, volumes


def check_tools(filesystems=("fat32",)):
    if sys.platform != "linux" or sys.version_info < (3, 10):
        raise Refusal("Linux and Python 3.10+ are required")
    if not hasattr(os, "O_TMPFILE") or not os.path.isdir("/proc/self/fd"):
        raise Refusal("safe creation requires O_TMPFILE and /proc/self/fd")
    names = ["sfdisk"]
    packages = ["fdisk/util-linux"]
    for filesystem, dependencies in FILESYSTEMS.items():
        if filesystem in filesystems:
            names.extend(dependencies)
            packages.append("dosfstools" if filesystem == "fat32" else "exfatprogs")
    paths = {name: shutil.which(name) for name in names}
    missing = [name for name, path in paths.items() if path is None]
    if missing:
        raise Refusal(f"missing Linux tools: {', '.join(missing)} (packages: {', '.join(packages)})")
    return {name: os.path.abspath(path) for name, path in paths.items()}


def close_after_error(fd):
    try:
        os.close(fd)
    except (OSError, KeyboardInterrupt):
        # Keep the primary error (in particular DurabilityUnknown). On Linux
        # a failed close must not be retried: the fd may already be reused.
        pass


@contextmanager
def closing_fd(fd):
    try:
        yield fd
    except BaseException:
        close_after_error(fd)
        raise
    else:
        os.close(fd)


def open_parent(parts, absolute):
    # Walk one component at a time without resolving symlinks or reopening a
    # checked directory by name.
    flags = os.O_PATH | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open("/" if absolute else ".", flags)
    try:
        for part in parts:
            if part not in ("", "."):
                try:
                    child = os.open(part, flags, dir_fd=parent)
                except OSError as exc:
                    raise Refusal(f"cannot open output directory component {part!r} without following symlinks: {exc.strerror}") from exc
                previous, parent = parent, child
                os.close(previous)
    except BaseException:
        close_after_error(parent)
        raise
    return parent


@contextmanager
def destination(path):
    parts = path.split("/")
    name = parts.pop()
    if name in ("", ".", "..") or ".." in parts:
        raise Refusal("output must name a new file without '..' or a trailing slash")
    with closing_fd(open_parent(parts, path.startswith("/"))) as parent:
        try:
            os.stat(name, dir_fd=parent, follow_symlinks=False)
        except FileNotFoundError:
            pass
        else:
            raise Refusal(f"output already exists: {path!r}; overwrite is forbidden")
        yield parent, name


def fd_path(fd):
    return f"/proc/self/fd/{fd}"


@contextmanager
def anonymous_file(parent, size):
    try:
        fd = os.open(".", os.O_TMPFILE | os.O_RDWR, 0o600, dir_fd=parent)
    except OSError as exc:
        raise Refusal(f"cannot create an anonymous regular file (O_TMPFILE): {exc.strerror}") from exc
    with closing_fd(fd):
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 0
                or not os.path.samestat(info, os.stat(fd_path(fd)))):
            raise Refusal("cannot verify anonymous regular file through /proc/self/fd")
        os.ftruncate(fd, size)
        yield fd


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


def write_gpt(tools, fd, volumes):
    script = "label: gpt\nunit: sectors\nfirst-lba: 2048\n\n"
    for volume in volumes:
        script += (f"start={volume.start}, size={volume.sectors}, "
                   f'type={TYPES[volume.kind]}, name="{volume.label}"\n')
    run(tools["sfdisk"], fd, "--quiet", "--no-reread", "--no-tell-kernel",
        "--wipe", "never", "--wipe-partitions", "never", script=script)


def verify_gpt(sfdisk, fd, size, volumes):
    if os.fstat(fd).st_size != size * MIB:
        raise Refusal("image size differs from the GPT plan")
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


def verify_fat32(fd, volume):
    bpb = os.pread(fd, SECTOR, 0)
    if (os.fstat(fd).st_size != volume.sectors * SECTOR or len(bpb) != SECTOR
            or bpb[510:512] != b"\x55\xaa" or bpb[82:90] != b"FAT32   "
            or struct.unpack_from("<H", bpb, 11)[0] != SECTOR
            or struct.unpack_from("<II", bpb, 28) != (volume.start, volume.sectors)
            or bpb[71:82] != volume.label.encode("ascii").ljust(11)):
        raise Refusal(f"FAT32 geometry or label differs from the plan for {volume.label}")


def verify_exfat(fd, volume):
    boot = os.pread(fd, 12 * SECTOR, 0)
    if (os.fstat(fd).st_size != volume.sectors * SECTOR or len(boot) != 12 * SECTOR
            or boot[3:11] != b"EXFAT   " or boot[510:512] != b"\x55\xaa"
            or boot[108] != 9 or boot[109] > 16
            or boot != os.pread(fd, len(boot), len(boot))):
        raise Refusal(f"invalid exFAT boot regions for {volume.label}")
    offset, sectors, _, _, heap, clusters, root = struct.unpack_from("<QQIIIII", boot, 64)
    sectors_per_cluster = 1 << boot[109]
    # mkfs.exfat formats a standalone volume with PartitionOffset=0. The exFAT
    # spec allows zero to mean that the field should be ignored.
    if (offset not in (0, volume.start) or sectors != volume.sectors or heap < 24
            or heap + clusters * sectors_per_cluster > sectors or not 2 <= root < clusters + 2):
        raise Refusal(f"exFAT geometry differs from the plan for {volume.label}")
    root_start = (heap + (root - 2) * sectors_per_cluster) * SECTOR
    label = volume.label.encode("utf-16-le")
    # A fresh formatter puts the volume label in the first root cluster.
    # fsck checks the directory and the rest of the filesystem separately.
    labels = []
    for pos in range(root_start, root_start + sectors_per_cluster * SECTOR, SECTOR):
        block = os.pread(fd, SECTOR, pos)
        if len(block) != SECTOR:
            raise Refusal(f"short I/O verifying exFAT label for {volume.label}")
        for i in range(0, SECTOR, 32):
            entry = block[i:i + 32]
            if entry[0] == 0:
                break
            if entry[0] == 0x83:
                labels.append((entry[1], entry[2:2 + len(label)]))
        else:
            continue
        break
    if labels != [(len(volume.label), label)]:
        raise Refusal(f"exFAT label differs from the plan for {volume.label}")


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
            raise Refusal(f"invalid extent copying volume {volume.label}")
        while offset < stop:
            block = os.pread(source, min(MIB, stop - offset), offset)
            if not block or os.pwrite(dest, block, volume.start * SECTOR + offset) != len(block):
                raise Refusal(f"short I/O copying volume {volume.label}")
            offset += len(block)


def publish(image, parent, name, publication):
    # The pinned O_PATH descriptor cannot be fsynced. Open the same directory
    # relative to it, without looking the original path up again.
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    with closing_fd(os.open(".", flags, dir_fd=parent)) as directory:
        os.fsync(image)
        try:
            # Follow only the kernel's fd link as source. Never replace or
            # follow the destination, even if it appeared during creation.
            try:
                os.link(fd_path(image), name, dst_dir_fd=directory, follow_symlinks=True)
            except FileExistsError as exc:
                raise Refusal("output appeared during creation; overwrite is forbidden") from exc
            except OSError as exc:
                raise Refusal(f"cannot publish image atomically: {exc.strerror}") from exc
            try:
                os.fsync(directory)
                publication.durable = True
            except OSError as exc:
                raise DurabilityUnknown(
                    f"image was linked, but durability is unknown: directory fsync: {exc.strerror}; "
                    "check the output before retrying") from exc
        except KeyboardInterrupt as exc:
            if publication.durable:
                raise
            raise DurabilityUnknown("interrupted during publication; image may exist and durability is unknown") from exc


def create(parent, name, tools, size, volumes, publication):
    with anonymous_file(parent, size * MIB) as image:
        write_gpt(tools, image, volumes)
        for volume in volumes:
            with anonymous_file(parent, volume.sectors * SECTOR) as fs:
                mkfs, fsck = FILESYSTEMS[volume.filesystem]
                if volume.filesystem == "fat32":
                    run(tools[mkfs], fs, "-F", "32", "-S", str(SECTOR),
                        "-h", str(volume.start), "-n", volume.label)
                    verify_fat32(fs, volume)
                else:
                    # exfatprogs defaults to 512-byte sectors for a regular file.
                    run(tools[mkfs], fs, "-L", volume.label)
                    verify_exfat(fs, volume)
                run(tools[fsck], fs, "-n")
                copy_volume(fs, image, volume)
        verify_gpt(tools["sfdisk"], image, size, volumes)
        publish(image, parent, name, publication)


def print_line(message, stream):
    try:
        print(message, file=stream, flush=True)
    except OSError:
        # Python would retry a failed buffered write at shutdown, potentially
        # printing an ignored exception and overriding the CLI exit status.
        try:
            fd = stream.fileno()
            with open(os.devnull, "wb") as sink:
                os.dup2(sink.fileno(), fd)
        except (OSError, ValueError):
            pass
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=(
        "Example: %(prog)s --partition BOOT:64MiB:esp --partition DATA:128MiB:exfat disk.img"))
    parser.add_argument("output", nargs="?", help="new image path (parent directory must exist)")
    parser.add_argument("--partition", "-p", action="append", default=[], type=volume_spec,
                        metavar="LABEL:SIZE[:TYPE[:FS]]",
                        help="add a partition (type: data [default] or esp; FS: fat32 [default] or exfat for data)")
    parser.add_argument("--size", type=size_mib, metavar="SIZE",
                        help="total image size in MiB or GiB (default: minimum that fits)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="check inputs and print the layout without writing")
    mode.add_argument("--check-tools", action="store_true", help="check FAT32 host dependencies without an output path")
    args = parser.parse_args()
    if args.check_tools and (args.output is not None or args.partition or args.size is not None):
        parser.error("--check-tools does not take image or partition arguments")
    if not args.check_tools and (args.output is None or not args.partition):
        parser.error("creation and --dry-run require an output path and at least one --partition")
    publication = Publication()
    try:
        if args.check_tools:
            for name, path in check_tools().items():
                print_line(f"{name}: {path}", sys.stdout)
            return 0
        size, volumes = plan(args.size, args.partition)
        tools = check_tools({v.filesystem for v in volumes})
        with destination(args.output) as (parent, name):
            print_line(f"{'Dry run: ' if args.dry_run else ''}GPT image {args.output!r}: {size} MiB, {SECTOR}-byte sectors", sys.stdout)
            for i, volume in enumerate(volumes, 1):
                fs_name = "FAT32" if volume.filesystem == "fat32" else "exFAT"
                print_line(f"  {i:3d}  {volume.label:<11}  {fs_name} {volume.kind:4}  "
                           f"{volume.sectors // ALIGN:5d} MiB  LBA {volume.start}–{volume.start + volume.sectors - 1}", sys.stdout)
            if not args.dry_run:
                create(parent, name, tools, size, volumes, publication)
        if not args.dry_run:
            print_line(f"Created {args.output!r}", sys.stdout)
        return 0
    except (DurabilityUnknown, OSError, Refusal, KeyboardInterrupt) as exc:
        interrupted = isinstance(exc, KeyboardInterrupt)
        if isinstance(exc, DurabilityUnknown):
            message = f"Error: {args.output!r}: {exc}"
        elif publication.durable:
            detail = "interrupted" if interrupted else str(exc)
            message = f"Error: {args.output!r}: image was published and synced; subsequent error: {detail}"
        elif interrupted:
            message = "Interrupted"
        else:
            message = f"Refused: {exc}"
        try:
            print_line(message, sys.stderr)
        except OSError:
            pass  # Diagnostics are best effort; keep the operation's exit status.
        return 130 if interrupted else 1


if __name__ == "__main__":
    sys.exit(main())
