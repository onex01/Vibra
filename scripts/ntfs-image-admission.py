#!/usr/bin/env python3
"""Read-only metadata screen for a one-sector NTFS replacement candidate."""

import argparse
from dataclasses import dataclass
import os
import re
import stat


SECTOR, CLUSTER, RECORD = 512, 4096, 1024
MIN_IMAGE, MAX_IMAGE = 4 << 20, 32 << 20
SI, FN, SD, VOLINFO, DATA = 0x10, 0x30, 0x50, 0x70, 0x80
INDEX_ROOT, INDEX_ALLOC, BITMAP = 0x90, 0xA0, 0xB0
KNOWN_TYPES = {SI, FN, 0x40, SD, 0x60, VOLINFO, DATA, INDEX_ROOT, INDEX_ALLOC, BITMAP}
SYSTEM_NAMES = ("$MFT", "$MFTMirr", "$LogFile", "$Volume", "$AttrDef", ".",
                "$Bitmap", "$Boot", "$BadClus", "$Secure", "$UpCase", "$Extend")
USER_NAME = re.compile(r"[A-Za-z0-9._+-]{1,64}")


class Reject(ValueError):
    pass


def require(condition, reason):
    if not condition:
        raise Reject(reason)


def part(buf, offset, length):
    require(0 <= offset <= len(buf) and 0 <= length <= len(buf) - offset,
            "truncated field")
    return buf[offset:offset + length]


def num(buf, offset, length):
    return int.from_bytes(part(buf, offset, length), "little")


def text(buf):
    try:
        return buf.decode("utf-16le")
    except UnicodeDecodeError as exc:
        raise Reject("invalid UTF-16 name") from exc


def bit(buf, index):
    return bool(num(buf, index // 8, 1) & (1 << (index % 8)))


def snapshot(path):
    # O_PATH pins the object without opening a device for I/O. Don't follow
    # an image-path symlink or reopen that path after checking its type.
    pinned = os.open(path, os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        info = os.fstat(pinned)
        require(stat.S_ISREG(info.st_mode), "not a regular image file")
        require(MIN_IMAGE <= info.st_size <= MAX_IMAGE, "unsupported image size")
        fd = os.open(f"/proc/self/fd/{pinned}", os.O_RDONLY | os.O_CLOEXEC)
        try:
            raw = os.pread(fd, info.st_size, 0)
            after = os.fstat(fd)
            require(len(raw) == info.st_size, "short image read")
            require((info.st_size, info.st_mtime_ns, info.st_ctime_ns) ==
                    (after.st_size, after.st_mtime_ns, after.st_ctime_ns),
                    "image changed during read")
            return raw
        finally:
            os.close(fd)
    finally:
        os.close(pinned)


def fixups(raw, magic, header_end):
    require(raw[:4] == magic, f"invalid {magic.decode()} signature")
    offset, count = num(raw, 4, 2), num(raw, 6, 2)
    end = offset + 2 * count
    require(offset >= header_end and offset % 2 == 0 and end <= SECTOR - 2
            and count == len(raw) // SECTOR + 1, "invalid update sequence array")
    usn = part(raw, offset, 2)
    require(usn not in (b"\0\0", b"\xff\xff"), "invalid update sequence number")
    out = bytearray(raw)
    for i in range(1, count):
        tail = i * SECTOR - 2
        require(raw[tail:tail + 2] == usn, f"{magic.decode()} fixup mismatch")
        out[tail:tail + 2] = part(raw, offset + 2 * i, 2)
    return bytes(out), end


@dataclass(frozen=True)
class Run:
    lcn: int | None  # None is allowed only for the empty $BadClus:$Bad map.
    count: int
    size: int
    initialized: int


def run(attr, name_end, bad_map, clusters):
    first, last = num(attr, 16, 8), num(attr, 24, 8)
    off = num(attr, 32, 2)
    allocated, size, initialized = (num(attr, i, 8) for i in (40, 48, 56))
    require(first == 0 and not any(attr[34:40]), "unsupported VCN or compression unit")
    require(off >= name_end and off % 8 == 0 and off < len(attr), "invalid runlist offset")
    nw, dw = attr[off] & 15, attr[off] >> 4
    require(1 <= nw <= 8 and dw <= 8, "invalid runlist widths")
    count = num(attr, off + 1, nw)
    end = off + 1 + nw + dw
    require(num(attr, end, 1) == 0, "multiple runs are unsupported")
    require(0 < count <= clusters and last == count - 1 and allocated == count * CLUSTER
            and initialized <= size <= allocated, "invalid run length or data sizes")
    if bad_map:
        require(dw == 0 and count == clusters and size == allocated and initialized == 0,
                "unsupported $BadClus allocation")
        return Run(None, count, size, initialized)
    require(dw > 0, "sparse stream")
    lcn = int.from_bytes(part(attr, off + 1 + nw, dw), "little", signed=True)
    require(0 <= lcn <= clusters - count, "run outside volume")
    require(size == initialized, "uninitialized data")
    return Run(lcn, count, size, initialized)


@dataclass
class Record:
    seq: int
    flags: int
    links: int
    attrs: dict

    def get(self, kind, name="", storage=bytes):
        value = self.attrs.get((kind, name))
        require(isinstance(value, storage), f"missing or wrong form of attribute {kind:#x} {name}")
        return value


def record(raw, index, clusters):
    buf, usa_end = fixups(raw, b"FILE", 48)
    seq, links, offset, flags = (num(buf, i, 2) for i in (16, 18, 20, 22))
    used, allocated = num(buf, 24, 4), num(buf, 28, 4)
    require(allocated == RECORD and usa_end <= offset <= used - 4 <= RECORD - 4
            and offset % 8 == 0 and used % 8 == 0, "invalid FILE bounds")
    require(num(buf, 32, 8) == 0, "extension record is unsupported")
    if flags == 0:
        require(links == 0, "linked free FILE record")
        return Record(seq, flags, links, {})
    require(flags in (1, 3, 9, 13) and seq != 0 and num(buf, 44, 4) == index,
            "invalid FILE number, flags or sequence")
    attrs, instances = {}, set()
    previous_type = 0
    while offset <= used - 4:
        kind = num(buf, offset, 4)
        if kind == 0xFFFFFFFF:
            require(used - offset == 8, "invalid attribute end marker position")
            return Record(seq, flags, links, attrs)
        require(kind in KNOWN_TYPES and kind >= previous_type, "unsupported attribute type or order")
        previous_type = kind
        length = num(buf, offset + 4, 4)
        require(24 <= length <= used - offset and length % 8 == 0, "invalid attribute bounds")
        attr = part(buf, offset, length)
        nonresident, chars = attr[8:10]
        name_at, flags_attr, instance = (num(attr, i, 2) for i in (10, 12, 14))
        require(flags_attr == 0 and nonresident in (0, 1), "unsupported attribute flags or form")
        require(instance not in instances, "duplicate attribute instance")
        instances.add(instance)
        header = 64 if nonresident else 24
        require(length >= header, "truncated attribute header")
        name_end, name = header, ""
        if chars:
            require(name_at >= header and name_at % 2 == 0, "invalid attribute name offset")
            name_end = name_at + 2 * chars
            name = text(part(attr, name_at, 2 * chars))
            require(name and "\0" not in name, "invalid attribute name")
        key = (kind, name)
        require(key not in attrs, "duplicate attribute")
        if nonresident:
            require(kind in (DATA, SD, INDEX_ALLOC, BITMAP), "unexpected nonresident attribute")
            attrs[key] = run(attr, name_end, index == 8 and key == (DATA, "$Bad"), clusters)
        else:
            start = num(attr, 20, 2)
            require(start >= name_end and start % 8 == 0 and attr[23] == 0
                    and attr[22] == (1 if kind == FN else 0), "invalid resident value header")
            attrs[key] = part(attr, start, num(attr, 16, 4))
        offset += length
    raise Reject("missing attribute end marker")


def stream(image, run):
    require(run.lcn is not None, "expected an allocated stream")
    return part(image, run.lcn * CLUSTER, run.size)


def filename(buf):
    require(len(buf) >= 66 and 0 < buf[64] and len(buf) == 66 + 2 * buf[64]
            and buf[65] <= 3, "invalid FILE_NAME")
    name = text(buf[66:])
    require(not any(c in name for c in "\0/\\"), "invalid FILE_NAME text")
    return num(buf, 0, 8), buf[65], name


def ref(index, rec):
    return index | rec.seq << 48


def index_entries(buf, base, usa_end, internal):
    start, end, allocated = (num(buf, base + i, 4) for i in (0, 4, 8))
    require(part(buf, base + 12, 4) == bytes([internal, 0, 0, 0])
            and 16 <= start < end <= allocated == len(buf) - base
            and start % 8 == end % 8 == 0 and base + start >= usa_end,
            "invalid directory index header")
    entries = []
    pos = base + start
    while pos < base + end:
        length, key_len, flags, reserved = (num(buf, pos + i, 2) for i in (8, 10, 12, 14))
        require(16 <= length <= base + end - pos and length % 8 == 0 and reserved == 0,
                "invalid directory index entry bounds")
        if flags == (3 if internal else 2):
            require(key_len == 0 and pos + length == base + end
                    and length == (24 if internal else 16) and num(buf, pos, 8) == 0
                    and (not internal or num(buf, pos + 16, 8) == 0),
                    "unsupported directory index terminator")
            return entries
        require(not internal and flags == 0 and length == (16 + key_len + 7) // 8 * 8,
                "unsupported directory index topology or entry")
        entries.append((num(buf, pos, 8), filename(part(buf, pos + 16, key_len))))
        pos += length
    raise Reject("missing directory index terminator")


def root_entries(image, root):
    value = root.get(INDEX_ROOT, "$I30")
    require(part(value, 0, 16) == b"\x30\0\0\0\1\0\0\0\0\x10\0\0\1\0\0\0",
            "unsupported $I30 type, collation or block size")
    index_entries(value, 16, 0, True)
    alloc = root.get(INDEX_ALLOC, "$I30", Run)
    require(alloc.size == CLUSTER and alloc.count == 1
            and root.get(BITMAP, "$I30") == b"\1" + b"\0" * 7,
            "unsupported $I30 index allocation")
    leaf, usa_end = fixups(stream(image, alloc), b"INDX", 40)
    require(num(leaf, 16, 8) == 0, "invalid index VCN")
    return index_entries(leaf, 24, usa_end, False)


@dataclass(frozen=True)
class Candidate:
    record: int
    offset: int
    length: int


def inspect(image, name, length):
    require(USER_NAME.fullmatch(name) and name not in (".", "..") and not name.endswith("."),
            "unsupported target name")
    require(0 < length <= SECTOR, "replacement must fit in one sector")
    require(MIN_IMAGE <= len(image) <= MAX_IMAGE and len(image) % CLUSTER == 0,
            "unsupported image geometry")
    boot = image[:SECTOR]
    require(boot[3:11] == b"NTFS    " and boot[11:14] == b"\x00\x02\x08"
            and boot[14:21] == b"\0" * 7 and boot[22:32] == b"\0" * 10
            and boot[32:36] == b"\0" * 4 and boot[64:72] == b"\xf6\0\0\0\1\0\0\0"
            and boot[510:512] == b"\x55\xaa", "unsupported NTFS boot geometry")
    sectors = num(boot, 40, 8)
    require(sectors + 1 == len(image) // SECTOR and boot == image[-SECTOR:],
            "volume length or backup boot sector mismatch")
    clusters = sectors // (CLUSTER // SECTOR)
    mft_lcn, mirror_lcn = num(boot, 48, 8), num(boot, 56, 8)
    require(0 < mft_lcn < clusters and 0 < mirror_lcn < clusters, "invalid MFT locations")
    mft = record(part(image, mft_lcn * CLUSTER, RECORD), 0, clusters)
    mft_run = mft.get(DATA, storage=Run)
    require(mft_run.lcn == mft_lcn and mft_run.size % RECORD == 0, "invalid $MFT extent")
    table = stream(image, mft_run)
    slots = len(table) // RECORD
    require(64 <= slots <= 256, "unsupported number of MFT records")
    mirror = record(part(table, RECORD, RECORD), 1, clusters).get(DATA, storage=Run)
    require(mirror.lcn == mirror_lcn and mirror.count == 1 and mirror.size == CLUSTER
            and table[:CLUSTER] == stream(image, mirror), "$MFTMirr mismatch")
    volume = record(part(table, 3 * RECORD, RECORD), 3, clusters).get(VOLINFO)
    require(len(volume) == 12 and volume[:10] == b"\0" * 8 + b"\3\1",
            "unsupported $VOLUME_INFORMATION")
    require(not volume[10] & 1, "dirty NTFS volume")
    require(volume[10:] == b"\0\0", "unsupported NTFS volume flags")
    logfile = record(part(table, 2 * RECORD, RECORD), 2, clusters).get(DATA, storage=Run)
    require(logfile.size >= 2 * CLUSTER and logfile.size == logfile.count * CLUSTER
            and stream(image, logfile).count(0xFF) == logfile.size,
            "$LogFile is not in the erased state; replay status unproven")

    mft_bitmap = stream(image, mft.get(BITMAP, storage=Run))
    require(len(mft_bitmap) == (slots + 63) // 64 * 8, "invalid $MFT bitmap size")
    require(not any(bit(mft_bitmap, i) for i in range(slots, len(mft_bitmap) * 8)),
            "occupied $MFT bitmap tail")
    records = {}
    owners = [None] * clusters
    for index in range(slots):
        rec = record(part(table, index * RECORD, RECORD), index, clusters)
        require(bool(rec.flags) == bit(mft_bitmap, index), "$MFT allocation bit mismatch")
        if rec.flags:
            records[index] = rec
            for key, value in rec.attrs.items():
                if isinstance(value, Run) and value.lcn is not None:
                    for lcn in range(value.lcn, value.lcn + value.count):
                        require(owners[lcn] is None, "overlapping cluster allocation")
                        owners[lcn] = (index, key)

    require(all(i in records for i in range(16)), "missing reserved MFT record")
    require(owners[0] == (7, (DATA, "")), "cluster zero does not belong to $Boot")
    require(records[8].get(DATA, "$Bad", Run).lcn is None, "missing empty bad-cluster map")
    bitmap = stream(image, records[6].get(DATA, storage=Run))
    require(len(bitmap) == (clusters + 63) // 64 * 8, "invalid $Bitmap size")
    require(all(bit(bitmap, i) == (owner is not None) for i, owner in enumerate(owners)),
            "$Bitmap disagrees with cluster owners")
    require(all(bit(bitmap, i) for i in range(clusters, len(bitmap) * 8)), "free $Bitmap tail")

    root = records[5]
    require(root.flags == 3, "invalid root record")
    root_ref = ref(5, root)
    indexed = {}
    upcase = stream(image, records[10].get(DATA, storage=Run))
    require(len(upcase) == 65536 * 2 and all(num(upcase, 2 * code, 2) == ord(chr(code).upper())
                                            for code in range(128)), "unsupported ASCII $UpCase")
    previous = ""
    for file_ref, key in root_entries(image, root):
        parent, _, indexed_name = key
        require(indexed_name.lower() != "hiberfil.sys", "possible hibernation file")
        require(indexed_name.isascii() and indexed_name.upper() > previous,
                "unsupported or unsorted root names")
        previous = indexed_name.upper()
        require(parent == root_ref and file_ref not in indexed, "invalid or duplicate root reference")
        indexed[file_ref] = key

    target = None
    for index, rec in records.items():
        if 12 <= index < 16:
            require(rec.flags == 1 and rec.links == 0 and (FN, "") not in rec.attrs,
                    "unexpected reserved record")
            continue
        require(sum(kind == FN for kind, _ in rec.attrs) == 1, "unsupported FILE_NAME attributes")
        key = filename(rec.get(FN))
        parent, namespace, entry = key
        if 16 <= index < 64:
            require(index in (24, 25, 26) and rec.flags == 13 and rec.links == 1
                    and parent == ref(11, records[11])
                    and entry == ("$Quota", "$ObjId", "$Reparse")[index - 24],
                    "unsupported system record")
            continue
        require(entry.lower() != "hiberfil.sys", "possible hibernation file")
        require(rec.links == 1 and indexed.pop(ref(index, rec), None) == key
                and parent == root_ref, "root index and FILE_NAME disagree")
        if index < 12:
            require(entry == SYSTEM_NAMES[index], "unexpected system filename")
            continue
        require(rec.flags == 1 and namespace == 0 and USER_NAME.fullmatch(entry)
                and not entry.endswith("."), "unsupported user file or namespace")
        require(set(rec.attrs) <= {(SI, ""), (FN, ""), (SD, ""), (DATA, "")},
                "unsupported user attributes or named streams")
        standard = rec.get(SI)
        require(len(standard) in (48, 72) and num(standard, 32, 4) & ~0x20 == 0
                and num(rec.get(FN), 56, 4) & ~0x20 == 0, "unsupported user file flags")
        if (SD, "") in rec.attrs:
            rec.get(SD)
        require((DATA, "") in rec.attrs, "missing unnamed user $DATA")
        if entry == name:
            target = (index, rec.attrs[DATA, ""])
    require(not indexed, "dangling root index reference")
    require(target is not None, "target not found (exact spelling required)")
    index, data = target
    require(isinstance(data, Run), "resident target data would require modifying the MFT")
    require(data.count == 1 and data.size == data.initialized == length,
            "target must use one cluster and keep its initialized length")
    return Candidate(index, data.lcn * CLUSTER, data.size)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", help="offline, whole-volume regular image file")
    parser.add_argument("name", help="exact root filename")
    parser.add_argument("length", type=int, help="proposed replacement length in bytes")
    args = parser.parse_args()
    try:
        result = inspect(snapshot(args.image), args.name, args.length)
    except (Reject, OSError) as exc:
        parser.exit(1, f"rejected: {exc}\n")
    print(f"metadata candidate: record={result.record} offset={result.offset} length={result.length}")


if __name__ == "__main__":
    main()
