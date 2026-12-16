#!/usr/bin/env python3
"""NTFS tools build and read disposable images; only tests mutate fixtures."""

import errno
import os
from pathlib import Path
import re
import runpy
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "scripts/ntfs-image-admission.py"
ADMISSION = runpy.run_path(str(SCRIPT))
SECTOR, CLUSTER, RECORD = 512, 4096, 1024
OLD = bytes(range(200)) * 2


def tool(*args, expected=0):
    p = subprocess.run(args, capture_output=True, check=False, env={**os.environ, "LC_ALL": "C"})
    if p.returncode != expected:
        raise AssertionError(f"{args}: exit={p.returncode}\n{p.stdout!r}\n{p.stderr!r}")
    return p.stdout if expected == 0 else p.stderr


def attribute(image, record, kind):
    # Locate fields to corrupt, without using the analyzer.
    pos = record + struct.unpack_from("<H", image, record + 20)[0]
    while True:
        attr_type, length = struct.unpack_from("<II", image, pos)
        if attr_type == kind:
            return pos
        if attr_type == 0xFFFFFFFF or not length:
            raise AssertionError(f"missing fixture attribute {kind:#x}")
        pos += length


class AdmissionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory(prefix="vibra-ntfs-")
        cls.addClassCleanup(temp.cleanup)
        cls.directory = Path(temp.name)
        cls.image = cls.directory / "base.img"
        with cls.image.open("xb") as out:
            out.truncate(8 << 20)
        tool("mkntfs", "-F", "-Q", "-s", "512", "-c", "4096", cls.image)
        source = cls.directory / "source"
        for name, data in [("data.bin", OLD + b"x" * 450), ("small.txt", b"resident")]:
            source.write_bytes(data)
            tool("ntfscp", cls.image, source, "/" + name)
        listing = tool("ntfsls", "-i", cls.image).decode()
        cls.inode = int(re.search(r"^\s*(\d+)\s+data\.bin$", listing, re.M)[1])
        tool("ntfstruncate", cls.image, str(cls.inode), str(len(OLD)))
        cls.raw = cls.image.read_bytes()

    def run_admission(self, path, name, size, expected=0):
        return tool(sys.executable, "-B", SCRIPT, path, name, str(size), expected=expected)

    def reject(self, raw, reason, name="data.bin", size=len(OLD)):
        img = self.directory / "reject.img"
        img.write_bytes(raw)
        self.assertIn(reason.encode(), self.run_admission(img, name, size, expected=1))
        self.assertEqual(img.read_bytes(), raw)

    def lcn(self, flag, value):
        report = tool("ntfscluster", flag, str(value), self.image).decode()
        return int(re.search(r"^\s*0\s+(\d+)\s+\d+\s*$", report, re.M)[1])

    def test_external_readers_and_placement(self):
        lcn = self.lcn("-F", "/data.bin")
        expected = f"metadata candidate: record={self.inode} offset={lcn * CLUSTER} length={len(OLD)}\n"
        self.assertEqual(self.run_admission(self.image, "data.bin", len(OLD)).decode(), expected)
        self.assertEqual(tool("ntfscat", self.image, "/data.bin"), OLD)
        self.assertEqual(self.raw[lcn * CLUSTER:lcn * CLUSTER + len(OLD)], OLD)
        self.assertIn(b"/data.bin/$DATA", tool("ntfscluster", "-c", str(lcn), self.image))
        tool("ntfsfix", "-n", self.image)  # Limited diagnostic; not fsck.
        self.assertEqual(self.image.read_bytes(), self.raw)

    def test_request_and_storage_rejections(self):
        self.reject(self.raw, "resident target", "small.txt", len(b"resident"))
        self.reject(self.raw, "keep its initialized length", size=len(OLD) + 1)
        self.reject(self.raw, "must fit in one sector", size=513)
        self.reject(self.raw, "exact spelling required", "DATA.BIN")
        self.reject(self.raw, "unsupported target name", "../data.bin")
        self.reject(self.raw[:-SECTOR], "image geometry")
        link = self.directory / "symlink.img"
        link.symlink_to(self.image)
        self.assertIn(b"not a regular image", self.run_admission(link, "data.bin", len(OLD), 1))
        fifo = self.directory / "fifo.img"
        os.mkfifo(fifo)
        self.assertIn(b"not a regular image", self.run_admission(fifo, "data.bin", len(OLD), 1))
        self.assertEqual(self.image.read_bytes(), self.raw)

    def test_dirty_and_replay_even_when_boot_and_mirror_agree(self):
        mft, mirror, logfile = (self.lcn("-I", i) * CLUSTER for i in (0, 1, 2))
        for flag, expected in [(1, "dirty NTFS"), (2, "volume flags")]:
            raw = bytearray(self.raw)
            for start in (mft, mirror):
                info = attribute(raw, start + 3 * RECORD, 0x70)
                value, = struct.unpack_from("<H", raw, info + 20)
                raw[info + value + 10] = flag
            self.reject(raw, expected)
        raw = bytearray(self.raw)
        raw[logfile:logfile + 4] = b"RSTR"
        self.reject(raw, "replay status unproven")
        raw = bytearray(self.raw)
        raw[logfile + 2 * CLUSTER] = 0  # Don't only check restart pages.
        self.reject(raw, "replay status unproven")

    def test_hibernation_name(self):
        img = self.directory / "hiber.img"
        img.write_bytes(self.raw)
        source = self.directory / "hiber-src"
        source.write_bytes(b"candidate for hibernation marker")
        tool("ntfscp", img, source, "/HiBeRfIl.SyS")
        self.reject(img.read_bytes(), "possible hibernation file")

    def test_named_stream(self):
        img = self.directory / "ads.img"
        img.write_bytes(self.raw)
        source = self.directory / "ads-src"
        source.write_bytes(b"a different stream")
        tool("ntfscp", "-N", "extra", img, source, "/data.bin")
        self.reject(img.read_bytes(), "named streams")

    def test_metadata_faults(self):
        mft, mirror, bitmap = (self.lcn("-I", i) * CLUSTER for i in (0, 1, 6))
        mft_bitmap = 2 * CLUSTER  # Verified below from $MFT:$BITMAP mapping pairs.
        mft_map = attribute(self.raw, mft, 0xB0)
        off, = struct.unpack_from("<H", self.raw, mft_map + 32)
        self.assertEqual(self.raw[mft_map + off:mft_map + off + 4], b"\x11\x01\x02\x00")
        file = mft + self.inode * RECORD
        data = attribute(self.raw, file, 0x80)
        standard = attribute(self.raw, file, 0x10)
        off, = struct.unpack_from("<H", self.raw, standard + 20)
        first_pair = data + struct.unpack_from("<H", self.raw, data + 32)[0]
        width = self.raw[first_pair] >> 4
        self.assertEqual(self.raw[first_pair] & 15, 1)
        lcn = self.lcn("-F", "/data.bin")
        root_report = tool("ntfscluster", "-I", "5", self.image).decode()
        idx_lcn = int(re.search(r"0xa0 - non-resident[^\n]*\n[^\n]*\n\s*0\s+(\d+)", root_report)[1])
        cases = [
            (len(self.raw) - SECTOR, b"\x00", "backup boot sector"),
            (mirror + 12, bytes([self.raw[mirror + 12] ^ 1]), "$MFTMirr mismatch"),
            (file + 510, b"\xff\xff", "FILE fixup mismatch"),
            (file + 1022, b"\xff\xff", "FILE fixup mismatch"),
            (file + 4, b"\x14\0", "update sequence array"),
            (file + 6, b"\x02\0", "update sequence array"),
            (file + 18, b"\x02", "root index and FILE_NAME disagree"),
            (file + 32, b"\x01", "extension record"),
            (idx_lcn * CLUSTER + 510, b"\xff\xff", "INDX fixup mismatch"),
            (file + 16, b"\x02", "root index and FILE_NAME disagree"),
            (standard + off + 32, b"\x21", "user file flags"),
            (data, b"\x20", "unsupported attribute type"),
            (data + 4, b"\x00\x00\x00\x00", "attribute bounds"),
            (data + 12, b"\x01\0", "attribute flags"),
            (data + 12, b"\0\x40", "attribute flags"),
            (data + 12, b"\0\x80", "attribute flags"),
            (data + 24, b"\x01", "invalid run length"),
            (data + 56, (len(OLD) - 1).to_bytes(8, "little"), "uninitialized data"),
            (first_pair, b"\x01\x01\x00", "sparse stream"),
            (first_pair + 2, b"\xff" * width, "run outside volume"),
            (first_pair + 2, (mft // CLUSTER).to_bytes(width, "little"), "overlapping cluster"),
            (first_pair + 2 + width, b"\x11", "multiple runs"),
            (mft_bitmap + self.inode // 8,
             bytes([self.raw[mft_bitmap + self.inode // 8] ^ (1 << (self.inode % 8))]),
             "$MFT allocation bit"),
            (bitmap + lcn // 8, bytes([self.raw[bitmap + lcn // 8] ^ (1 << (lcn % 8))]),
             "$Bitmap disagrees"),
            (bitmap + 100, bytes([self.raw[bitmap + 100] ^ 1]), "$Bitmap disagrees"),
            (bitmap + 255, bytes([self.raw[bitmap + 255] ^ 128]), "free $Bitmap tail"),
        ]
        for pos, payload, expected in cases:
            with self.subTest(field=expected, offset=pos, payload=payload):
                raw = bytearray(self.raw)
                raw[pos:pos + len(payload)] = payload
                self.reject(raw, expected)

    def test_io_faults_no_writable_image_open(self):
        for injection in ({"side_effect": OSError(errno.EIO, "injected read fault")},
                          {"return_value": self.raw[:-SECTOR]}):
            opened = []
            actual = os.open

            def track(path, flags):
                self.assertEqual(flags & os.O_ACCMODE, os.O_RDONLY)
                self.assertFalse(flags & (os.O_CREAT | os.O_TRUNC))
                fd = actual(path, flags)
                opened.append(fd)
                return fd

            with self.subTest(mode=tuple(injection)), patch.object(os, "open", track), \
                    patch.object(os, "pread", **injection):
                with self.assertRaises((OSError, ADMISSION["Reject"])):
                    ADMISSION["snapshot"](self.image)
            self.assertEqual(len(opened), 2)
            for fd in opened:
                with self.assertRaises(OSError) as exc:
                    os.fstat(fd)
                self.assertEqual(exc.exception.errno, errno.EBADF)
            self.assertEqual(self.image.read_bytes(), self.raw)


if __name__ == "__main__":
    unittest.main(verbosity=2)
