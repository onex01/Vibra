#!/usr/bin/env python3
"""Integration and fail-closed tests with disposable image files only."""

import errno
import json
import os
from pathlib import Path
import runpy
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "scripts/gpt-fat32-image.py"
IMAGE = runpy.run_path(str(SCRIPT))
MIB = 1 << 20


class ImageTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.output = self.root / "new disk.img"

    def cli(self, *args, env=None):
        return subprocess.run([sys.executable, "-B", SCRIPT, *args], capture_output=True,
                              text=True, env=env, timeout=30)

    def refuse(self, message, *args, env=None):
        proc = self.cli(*args, env=env)
        self.assertNotEqual(proc.returncode, 0, proc.stdout)
        self.assertIn(message, proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_dry_run(self):
        proc = self.cli("--dry-run", "-p", "BOOT:64:esp", "-p", "DATA:128MiB", self.output)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Dry run:", proc.stdout)
        self.assertIn("194 MiB", proc.stdout)
        self.assertIn("LBA 2048–133119", proc.stdout)
        self.assertIn("LBA 133120–395263", proc.stdout)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_gpt_and_two_fat32_volumes(self):
        proc = self.cli("--size", "160MiB", "-p", "BOOT:64:esp", "-p", "DATA_123456:64", self.output)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        info = self.output.lstat()
        self.assertTrue(stat.S_ISREG(info.st_mode))
        self.assertEqual((info.st_nlink, info.st_size), (1, 160 * MIB))
        subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)
        parts = json.loads(subprocess.check_output(["sfdisk", "--json", self.output]))["partitiontable"]
        self.assertEqual((parts["label"], parts["sectorsize"]), ("gpt", 512))
        self.assertEqual([(p["name"], p["start"], p["size"], p["type"]) for p in parts["partitions"]], [
            ("BOOT", 2048, 131072, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"),
            ("DATA_123456", 133120, 131072, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"),
        ])
        with self.output.open("rb") as disk:
            self.assertEqual(disk.read(512)[450], 0xEE)  # protective MBR
            disk.seek(-512, os.SEEK_END)
            self.assertEqual(disk.read(8), b"EFI PART")  # backup GPT
            for entry in parts["partitions"]:
                disk.seek(entry["start"] * 512)
                bpb = disk.read(512)
                self.assertEqual(struct.unpack_from("<II", bpb, 28), (entry["start"], entry["size"]))
                self.assertEqual(bpb[71:90], entry["name"].encode().ljust(11) + b"FAT32   ")
                disk.seek(entry["start"] * 512)
                with tempfile.NamedTemporaryFile(dir=self.root) as partition:
                    for _ in range(entry["size"] * 512 // MIB):
                        partition.write(disk.read(MIB))
                    partition.flush()
                    subprocess.run(["fsck.fat", "-n", partition.name], check=True, capture_output=True)
        self.assertEqual(list(self.root.iterdir()), [self.output])

    def test_existing_files_and_special_entries(self):
        self.output.write_bytes(b"keep me")
        alias = self.root / "hard-link"
        alias.hardlink_to(self.output)
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        for path in (self.output, alias, fifo, self.root, "/dev/null"):
            with self.subTest(path=path):
                self.refuse("already exists", "-p", "DATA:64", path)
        self.assertEqual(self.output.read_bytes(), b"keep me")
        self.assertEqual(alias.read_bytes(), b"keep me")
        self.assertTrue(stat.S_ISFIFO(fifo.lstat().st_mode))

    def test_symlinks_in_output_path(self):
        target = self.root / "real"
        target.mkdir()
        (target / "keep").write_bytes(b"untouched")
        parent_link = self.root / "parent-link"
        parent_link.symlink_to(target, target_is_directory=True)
        for link_target in (target / "keep", target / "absent"):
            self.output.symlink_to(link_target)
            self.refuse("already exists", "-p", "DATA:64", self.output)
            self.assertEqual(self.output.readlink(), link_target)
            self.output.unlink()
        self.refuse("without following symlinks", "-p", "DATA:64", parent_link / "out.img")
        self.assertEqual(list(target.iterdir()), [target / "keep"])
        self.assertEqual((target / "keep").read_bytes(), b"untouched")

    def test_invalid_layout_or_path(self):
        for args, error in (
            (("-p", "DATA:63"), "at least 64 MiB"),
            (("-p", "TOOLONG12345:64"), "uppercase FAT label"),
            (("-p", 'BAD",name:64'), "uppercase FAT label"),
            (("-p", "DATA:64:ext4"), "must be data or esp"),
            (("-p", "DATA:64", "-p", "DATA:64"), "must be unique"),
            (("-p", "DATA:64", "--size", "65"), "at least 66 MiB"),
            (("-p", "DATA:32GiB"), "layout exceeds"),
            (("-p", "DATA:64", "--size", "33GiB"), "size exceeds"),
            (("-p", "DATA:999999999999999MiB"), "whole MiB or GiB"),
        ):
            with self.subTest(args=args):
                self.refuse(error, *args, self.output)
        self.refuse("without '..'", "-p", "DATA:64", str(self.root / ".." / "out.img"))
        self.refuse("without '..'", "-p", "DATA:64", str(self.output) + "/")
        self.refuse("cannot open output directory", "-p", "DATA:64", self.output / "missing.img")
        self.assertEqual(list(self.root.iterdir()), [])

    def test_missing_tools(self):
        env = {**os.environ, "PATH": str(self.root)}
        self.refuse("missing Linux tools: sfdisk, mkfs.fat, fsck.fat", "--check-tools", env=env)
        self.refuse("missing Linux tools", "-p", "DATA:64", self.output, env=env)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_formatter_failure_does_not_publish(self):
        tools = self.root / "tools"
        tools.mkdir()
        for name in ("sfdisk", "fsck.fat"):
            (tools / name).symlink_to(shutil.which(name))
        formatter = tools / "mkfs.fat"
        formatter.write_text('#!/bin/sh\necho "injected formatter failure" >&2\nexit 42\n')
        formatter.chmod(0o700)
        env = {**os.environ, "PATH": str(tools)}
        self.refuse("mkfs.fat failed (42): injected formatter failure", "-p", "DATA:64", self.output, env=env)
        self.assertEqual(list(self.root.iterdir()), [tools])

    def test_target_inserted_at_publication(self):
        create = IMAGE["create"]
        size, volumes = IMAGE["plan"](None, [("DATA", 64, "data")])
        original_link = os.link
        victim = self.root / "victim"
        victim.write_bytes(b"untouched")

        def link_with_race(*args, **kwargs):
            self.output.symlink_to(victim)
            return original_link(*args, **kwargs)

        with IMAGE["destination"](str(self.output)) as (parent, name):
            with mock.patch.object(os, "link", side_effect=link_with_race):
                with self.assertRaisesRegex(IMAGE["Refusal"], "output appeared during creation"):
                    create(parent, name, IMAGE["check_tools"](), size, volumes)
        self.assertEqual(self.output.readlink(), victim)
        self.assertEqual(victim.read_bytes(), b"untouched")
        self.assertEqual(set(self.root.iterdir()), {self.output, victim})

    def test_no_fallback_if_safe_creation_is_unavailable(self):
        original_open = os.open

        def open_without_tmpfile(path, flags, *args, **kwargs):
            if flags & os.O_TMPFILE == os.O_TMPFILE:
                raise OSError(errno.EOPNOTSUPP, "injected O_TMPFILE failure")
            return original_open(path, flags, *args, **kwargs)

        size, volumes = IMAGE["plan"](None, [("DATA", 64, "data")])
        with IMAGE["destination"](str(self.output)) as (parent, name):
            with mock.patch.object(os, "open", side_effect=open_without_tmpfile):
                with self.assertRaisesRegex(IMAGE["Refusal"], "O_TMPFILE"):
                    IMAGE["create"](parent, name, IMAGE["check_tools"](), size, volumes)
        self.assertEqual(list(self.root.iterdir()), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
