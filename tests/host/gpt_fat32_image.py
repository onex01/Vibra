#!/usr/bin/env python3
"""Integration and fail-closed tests with disposable image files only."""

from contextlib import redirect_stderr, redirect_stdout
import errno
import fcntl
import io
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

    def tool_path(self, *names):
        tools = self.root / "tools"
        tools.mkdir()
        for name in names:
            (tools / name).symlink_to(shutil.which(name))
        return tools, {**os.environ, "PATH": str(tools)}

    def main_with_mocked_io(self, *args, stdout=None):
        stdout = io.StringIO() if stdout is None else stdout
        stderr = io.StringIO()
        with mock.patch.object(sys, "argv", [str(SCRIPT), *args, str(self.output)]):
            with redirect_stdout(stdout), redirect_stderr(stderr):
                code = IMAGE["main"]()
        return code, stdout.getvalue() if isinstance(stdout, io.StringIO) else None, stderr.getvalue()

    def inject_close_errors(self, failures):
        close = os.close

        def inject(fd):
            info = os.fstat(fd)
            if os.path.samestat(info, self.root.stat()):
                kind = "parent" if fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_PATH else "directory"
            elif stat.S_ISREG(info.st_mode):
                kind = {64 * MIB: "volume", 66 * MIB: "image"}.get(info.st_size)
            else:
                kind = None
            # Linux releases the fd even if close reports a writeback error.
            close(fd)
            if kind in failures:
                failures.remove(kind)
                raise OSError(errno.EIO, f"injected {kind} close failure")

        return mock.patch.object(os, "close", side_effect=inject)

    def test_dry_run(self):
        proc = self.cli("--dry-run", "-p", "BOOT:64:esp", "-p", "DATA:128MiB", self.output)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Dry run:", proc.stdout)
        self.assertIn("194 MiB", proc.stdout)
        self.assertIn("LBA 2048–133119", proc.stdout)
        self.assertIn("LBA 133120–395263", proc.stdout)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_exfat_dry_run(self):
        proc = self.cli("--dry-run", "-p", "BOOT:64:esp", "-p", "DATA:128MiB:data:exfat", self.output)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("FAT32 esp", proc.stdout)
        self.assertIn("exFAT data", proc.stdout)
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

    def test_gpt_with_fat32_esp_and_exfat_data(self):
        proc = self.cli("-p", "BOOT:64:esp", "-p", "DATA_123456:64:data:exfat", self.output)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("FAT32 esp", proc.stdout)
        self.assertIn("exFAT data", proc.stdout)
        self.assertEqual(self.output.stat().st_size, 130 * MIB)
        self.assertEqual(stat.S_IMODE(self.output.stat().st_mode) & 0o077, 0)
        subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)
        table = json.loads(subprocess.check_output(["sfdisk", "--json", self.output]))["partitiontable"]
        self.assertEqual((table["label"], table["sectorsize"]), ("gpt", 512))
        self.assertEqual([(p["name"], p["start"], p["size"], p["type"]) for p in table["partitions"]], [
            ("BOOT", 2048, 131072, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"),
            ("DATA_123456", 133120, 131072, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"),
        ])
        with self.output.open("rb") as disk:
            for entry, checker in zip(table["partitions"], ("fsck.fat", "fsck.exfat")):
                disk.seek(entry["start"] * 512)
                with tempfile.NamedTemporaryFile(dir=self.root) as partition:
                    for _ in range(entry["size"] * 512 // MIB):
                        block = disk.read(MIB)
                        self.assertEqual(len(block), MIB)
                        partition.write(block)
                    partition.flush()
                    if checker == "fsck.exfat":
                        partition.seek(0)
                        boot = partition.read(512)
                        self.assertEqual(boot[3:11], b"EXFAT   ")
                        offset, length = struct.unpack_from("<QQ", boot, 64)
                        self.assertIn(offset, (0, entry["start"]))
                        self.assertEqual(length, entry["size"])
                        self.assertEqual(boot[108], 9)
                        heap, root = struct.unpack_from("<I4xI", boot, 88)
                        partition.seek((heap + ((root - 2) << boot[109])) * 512)
                        root_dir = partition.read(512 << boot[109])
                        entries = [root_dir[i:i + 32] for i in range(0, len(root_dir), 32)]
                        labels = [e[2:2 + e[1] * 2].decode("utf-16-le") for e in entries if e[0] == 0x83]
                        self.assertEqual(labels, [entry["name"]])
                    subprocess.run([checker, "-n", partition.name], check=True, capture_output=True)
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
            (("-p", "DATA:64:data:ext4"), "must be fat32 or exfat"),
            (("-p", "BOOT:64:esp:exfat"), "ESP must use FAT32"),
            (("-p", "DATA:63:exfat"), "at least 64 MiB"),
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

    def test_dependencies_follow_the_selected_filesystems(self):
        tools, env = self.tool_path("sfdisk", "mkfs.fat", "fsck.fat")
        proc = self.cli("--check-tools", env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        proc = self.cli("-p", "DATA:64", self.output, env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.output.unlink()
        self.refuse("missing Linux tools: mkfs.exfat, fsck.exfat", "-p", "DATA:64:exfat", self.output, env=env)
        for name in ("mkfs.fat", "fsck.fat"):
            (tools / name).unlink()
        for name in ("mkfs.exfat", "fsck.exfat"):
            (tools / name).symlink_to(shutil.which(name))
        proc = self.cli("-p", "DATA:64:exfat", self.output, env=env)
        self.assertEqual(proc.returncode, 0, proc.stderr)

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

    def test_exfat_formatter_and_checker_failure_do_not_publish(self):
        tools = self.root / "tools"
        tools.mkdir()
        names = ("sfdisk", "mkfs.exfat", "fsck.exfat")
        real_tools = {name: shutil.which(name) for name in names}
        for name in names:
            (tools / name).symlink_to(real_tools[name])
        env = {**os.environ, "PATH": str(tools)}
        for failing in ("mkfs.exfat", "fsck.exfat"):
            with self.subTest(failing=failing):
                tool = tools / failing
                tool.unlink()
                tool.write_text('#!/bin/sh\necho "injected exFAT tool failure" >&2\nexit 42\n')
                tool.chmod(0o700)
                self.refuse(f"{failing} failed (42): injected exFAT tool failure", "-p", "DATA:64:exfat", self.output, env=env)
                self.assertEqual(list(self.root.iterdir()), [tools])
                tool.unlink()
                tool.symlink_to(real_tools[failing])

    def test_target_inserted_at_publication(self):
        create = IMAGE["create"]
        size, volumes = IMAGE["plan"](None, [IMAGE["volume_spec"]("DATA:64:exfat")])
        original_link = os.link
        victim = self.root / "victim"
        victim.write_bytes(b"untouched")

        def link_with_race(*args, **kwargs):
            self.output.symlink_to(victim)
            return original_link(*args, **kwargs)

        with IMAGE["destination"](str(self.output)) as (parent, name):
            with mock.patch.object(os, "link", side_effect=link_with_race):
                with self.assertRaisesRegex(IMAGE["Refusal"], "output appeared during creation"):
                    create(parent, name, IMAGE["check_tools"](("exfat",)), size, volumes,
                           IMAGE["Publication"]())
        self.assertEqual(self.output.readlink(), victim)
        self.assertEqual(victim.read_bytes(), b"untouched")
        self.assertEqual(set(self.root.iterdir()), {self.output, victim})

    def test_no_fallback_if_safe_creation_is_unavailable(self):
        original_open = os.open

        def open_without_tmpfile(path, flags, *args, **kwargs):
            if flags & os.O_TMPFILE == os.O_TMPFILE:
                raise OSError(errno.EOPNOTSUPP, "injected O_TMPFILE failure")
            return original_open(path, flags, *args, **kwargs)

        size, volumes = IMAGE["plan"](None, [IMAGE["volume_spec"]("DATA:64")])
        with IMAGE["destination"](str(self.output)) as (parent, name):
            with mock.patch.object(os, "open", side_effect=open_without_tmpfile):
                with self.assertRaisesRegex(IMAGE["Refusal"], "O_TMPFILE"):
                    IMAGE["create"](parent, name, IMAGE["check_tools"](), size, volumes,
                                    IMAGE["Publication"]())
        self.assertEqual(list(self.root.iterdir()), [])

    def test_gpt_layout_mismatch_does_not_publish(self):
        main_globals = IMAGE["main"].__globals__
        run = main_globals["run"]

        def run_with_wrong_gpt(tool, fd, *args, **kwargs):
            result = run(tool, fd, *args, **kwargs)
            if args == ("--json",):
                table = json.loads(result)
                table["partitiontable"]["partitions"][0]["size"] -= 1
                return json.dumps(table)
            return result

        with mock.patch.dict(main_globals, run=run_with_wrong_gpt):
            rc, stdout, stderr = self.main_with_mocked_io("-p", "DATA:64:exfat")
        self.assertNotEqual(rc, 0)
        self.assertNotIn("Created", stdout)
        self.assertIn("GPT layout differs from the plan", stderr)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_fsync_failure_before_and_after_link(self):
        original_fsync = os.fsync
        for failing in ("image", "directory"):
            with self.subTest(failing=failing):
                calls = []

                def inject(fd):
                    expected_directory = stat.S_ISDIR(os.fstat(fd).st_mode)
                    kind = "directory" if expected_directory else "image"
                    calls.append(kind)
                    self.assertEqual(self.output.exists(), expected_directory)
                    if expected_directory:
                        self.assertTrue(os.path.samestat(os.fstat(fd), self.root.stat()))
                    if kind == failing:
                        raise OSError(errno.EIO, f"injected {kind} fsync failure")
                    original_fsync(fd)

                with mock.patch.object(os, "fsync", side_effect=inject):
                    rc, stdout, stderr = self.main_with_mocked_io("-p", "DATA:64:exfat")
                self.assertNotEqual(rc, 0)
                self.assertNotIn("Created", stdout)
                self.assertIn(f"injected {failing} fsync failure", stderr)
                if failing == "image":
                    self.assertEqual(calls, ["image"])
                    self.assertEqual(list(self.root.iterdir()), [])
                else:
                    self.assertEqual(calls, ["image", "directory"])
                    self.assertIn("durability is unknown", stderr)
                    subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)

    def test_close_failure_preserves_publication_state(self):
        for failing in ("volume", "directory", "image", "parent"):
            with self.subTest(failing=failing):
                failures = {failing}
                with self.inject_close_errors(failures):
                    rc, stdout, stderr = self.main_with_mocked_io("-p", "DATA:64:exfat")
                self.assertEqual(failures, set())
                self.assertEqual(rc, 1)
                self.assertNotIn("Created", stdout)
                self.assertIn(f"injected {failing} close failure", stderr)
                if failing == "volume":
                    self.assertIn("Refused:", stderr)
                    self.assertEqual(list(self.root.iterdir()), [])
                else:
                    self.assertIn("image was published and synced", stderr)
                    self.assertNotIn("Refused:", stderr)
                    self.assertEqual(list(self.root.iterdir()), [self.output])
                    subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)
                    self.output.unlink()

    def test_close_errors_do_not_mask_unknown_durability(self):
        original_fsync = os.fsync

        def inject(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode):
                raise OSError(errno.EIO, "injected directory fsync failure")
            original_fsync(fd)

        failures = {"directory", "image", "parent"}
        with mock.patch.object(os, "fsync", side_effect=inject), self.inject_close_errors(failures):
            rc, stdout, stderr = self.main_with_mocked_io("-p", "DATA:64:exfat")
        self.assertEqual(failures, set())
        self.assertEqual(rc, 1)
        self.assertNotIn("Created", stdout)
        self.assertIn("durability is unknown: directory fsync: injected directory fsync failure", stderr)
        self.assertNotIn("Refused:", stderr)
        self.assertEqual(list(self.root.iterdir()), [self.output])
        subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)

    def test_broken_stdout_after_or_before_publication(self):
        original_fsync = os.fsync
        for after_publication in (False, True):
            with self.subTest(after_publication=after_publication):
                read_fd, write_fd = os.pipe()
                with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "w", encoding="utf-8") as writer:
                    def disconnect_after_sync(fd):
                        original_fsync(fd)
                        if stat.S_ISDIR(os.fstat(fd).st_mode):
                            reader.close()

                    if not after_publication:
                        reader.close()
                    with mock.patch.object(os, "fsync", side_effect=disconnect_after_sync):
                        rc, _, stderr = self.main_with_mocked_io("-p", "DATA:64:exfat", stdout=writer)
                self.assertEqual(rc, 1)
                self.assertIn(os.strerror(errno.EPIPE), stderr)
                if after_publication:
                    self.assertIn("image was published and synced", stderr)
                    self.assertNotIn("Refused:", stderr)
                    self.assertEqual(list(self.root.iterdir()), [self.output])
                    subprocess.run(["sfdisk", "--verify", self.output], check=True, capture_output=True)
                else:
                    self.assertIn("Refused:", stderr)
                    self.assertEqual(list(self.root.iterdir()), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
