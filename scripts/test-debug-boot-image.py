#!/usr/bin/env python3
"""Host regression tests using disposable FAT32/GPT and hybrid ISO images."""

import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


sys.dont_write_bytecode = True
os.environ["PATH"] = os.environ.get("PATH", "") + ":/usr/sbin:/sbin"
SPEC = importlib.util.spec_from_file_location(
    "vibra_debug_boot_check", Path(__file__).with_name("check-debug-boot-image.py"),
)
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)
CONFIG = b"timeout: 0\n/Vibra\n    kernel_path: boot():/kernel.elf\n    cmdline: log=vibralog\n"
TOOLS = ("sfdisk", "mkfs.fat", "mcopy", "mmd", "mdel", "xorriso")
BUILDER = Path(__file__).resolve().with_name("build-debug-esp.sh")
REPO_CONFIG = BUILDER.parent.parent / "limine-debug.conf"


class ConfigTests(unittest.TestCase):
    def test_valid(self):
        CHECK.validate_config(CONFIG)

    def test_rejects_cross_partition_kernel(self):
        with self.assertRaises(CHECK.ImageError):
            CHECK.validate_config(CONFIG.replace(b"boot()", b"fslabel(VIBRA)"))

    def test_rejects_absent_duplicate_and_conflicting_log_policy(self):
        for policy in (b"", b"log=ram", b"log=vibralog log=vibralog", b"log=vibralog log=ram"):
            with self.subTest(policy=policy), self.assertRaises(CHECK.ImageError):
                CHECK.validate_config(CONFIG.replace(b"log=vibralog", policy))

    def test_rejects_missing_duplicate_kernel_path_and_invalid_utf8(self):
        for data in (CONFIG.replace(b"kernel_path:", b"other:"),
                     CONFIG + b"    kernel_path: boot():/kernel.elf\n", CONFIG + b"\xff"):
            with self.subTest(data=data), self.assertRaises(CHECK.ImageError):
                CHECK.validate_config(data)


@unittest.skipUnless(all(shutil.which(tool) for tool in ("bash", "mkfs.fat", "mcopy", "mmd", "mtype", "cmp")),
                     "ESP image builder tools are required")
class EspBuilderTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="vibra-esp-builder-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.kernel = self.root / "kernel.elf"
        self.kernel.write_bytes(b"\x7fELF test kernel\x00\xff" * 100)
        self.limine = self.root / "limine"
        self.limine.mkdir()
        self.loader = self.limine / "BOOTX64.EFI"
        self.loader.write_bytes(b"MZ test loader payload")
        self.image = self.root / "esp.img"
        self.sentinel = b"existing image must survive failed construction\x00\xff"
        self.image.write_bytes(self.sentinel)
        self.environment = dict(os.environ, KERNEL_ELF=str(self.kernel), LIMINE_DIR=str(self.limine))

    def run_builder(self, size="33", ok=True):
        result = subprocess.run(["bash", str(BUILDER), str(self.image), size],
                                env=self.environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(self.image.read_bytes(), self.sentinel)
            self.assertFalse(list(self.root.glob(".vibra-debug-esp.*.img")))
        return result

    def test_shell_syntax(self):
        subprocess.run(["bash", "-n", str(BUILDER)], check=True)

    def test_builder_copies_all_payload_and_replaces_existing_image(self):
        self.run_builder()
        self.assertEqual(self.image.stat().st_size, 33 * 1024 * 1024)
        for name, source in (("kernel.elf", self.kernel), ("limine/limine.conf", REPO_CONFIG),
                             ("EFI/BOOT/BOOTX64.EFI", self.loader)):
            with self.subTest(name=name):
                self.assertEqual(CHECK.command_digest(["mtype", "-i", str(self.image), f"::/{name}"]),
                                 CHECK.file_digest(source))

    def test_invalid_sizes_preserve_existing_image(self):
        for size in ("0", "32", "00032", "-1", "abc", "1.5"):
            with self.subTest(size=size):
                self.run_builder(size, ok=False)

    def test_missing_kernel_preserves_existing_image(self):
        self.kernel.unlink()
        self.run_builder(ok=False)

    def test_missing_loader_preserves_existing_image(self):
        self.loader.unlink()
        self.run_builder(ok=False)

    def test_insufficient_capacity_preserves_existing_image(self):
        with self.kernel.open("wb") as kernel:
            kernel.truncate(40 * 1024 * 1024)
        self.run_builder(ok=False)

    def test_output_cannot_replace_input(self):
        self.image = self.kernel
        self.sentinel = self.kernel.read_bytes()
        self.run_builder(ok=False)

    def test_output_symlink_preserves_target(self):
        target = self.root / "original.img"
        self.image.rename(target)
        self.image.symlink_to(target)
        self.run_builder(ok=False)
        self.assertTrue(self.image.is_symlink())
        self.assertEqual(target.read_bytes(), self.sentinel)


@unittest.skipUnless(all(shutil.which(tool) for tool in TOOLS),
                     "FAT32/GPT image tools and xorriso are required")
class ImageTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="vibra-boot-check-test-")
        cls.addClassCleanup(cls.temporary.cleanup)
        cls.root = Path(cls.temporary.name)
        cls.image = cls.root / "debug.img"
        cls.kernel = cls.root / "expected-kernel.elf"
        cls.config = cls.root / "expected-limine.conf"
        cls.loader = cls.root / "expected-BOOTX64.EFI"
        cls.kernel.write_bytes(b"\x7fELF disposable test kernel\x00\xff" * 100)
        cls.config.write_bytes(CONFIG)
        cls.loader.write_bytes(b"MZ disposable loader payload")
        cls.sectors = 33 * 2048
        cls.starts = [2048 + index * cls.sectors for index in range(3)]
        with cls.image.open("wb") as image:
            image.truncate(102 * 1024 * 1024)
        layout = "label: gpt\nunit: sectors\n\n" + "".join(
            f'start={start}, size={cls.sectors}, type={kind}, name="{label}"\n'
            for start, kind, label in zip(cls.starts, ("U", "L", "L"), ("VIBRA-ESP", "VIBRA", "VIBRALOG"))
        )
        cls.run_host("sfdisk", "--wipe", "always", cls.image, input=layout.encode())
        for start, label in zip(cls.starts, ("VIBRA-ESP", "VIBRA", "VIBRALOG")):
            cls.run_host("mkfs.fat", "-F", "32", "-n", label, "--offset", str(start),
                         cls.image, str(cls.sectors // 2))
        cls.run_host("mmd", "-i", cls.volume(0), "::/limine", "::/EFI", "::/EFI/BOOT")
        for index, target in ((0, "limine/limine.conf"), (1, "limine.conf")):
            cls.copy_fat(index, cls.kernel, "kernel.elf")
            cls.copy_fat(index, cls.config, target)
        cls.copy_fat(0, cls.loader, "EFI/BOOT/BOOTX64.EFI")

    @classmethod
    def run_host(cls, *arguments, **kwargs):
        return subprocess.run([str(argument) for argument in arguments], check=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs)

    @classmethod
    def volume(cls, index):
        return f"{cls.image}@@{cls.starts[index] * 512}"

    @classmethod
    def copy_fat(cls, index, source, target):
        cls.run_host("mcopy", "-o", "-i", cls.volume(index), source, f"::/{target}")

    def check(self, image=None):
        return CHECK.check_image(image or self.image, self.kernel, self.config)

    def test_usb_positive_and_read_only(self):
        before = CHECK.file_digest(self.image)
        self.assertFalse(self.check())
        self.assertEqual(before, CHECK.file_digest(self.image))

    def test_missing_esp_kernel(self):
        self.addCleanup(self.copy_fat, 0, self.kernel, "kernel.elf")
        self.run_host("mdel", "-i", self.volume(0), "::/kernel.elf")
        with self.assertRaisesRegex(CHECK.ImageError, "cannot read.*kernel.elf"):
            self.check()

    def test_mismatched_esp_kernel(self):
        self.addCleanup(self.copy_fat, 0, self.kernel, "kernel.elf")
        self.copy_fat(0, self.loader, "kernel.elf")
        with self.assertRaisesRegex(CHECK.ImageError, "kernel.elf differs"):
            self.check()

    def test_mismatched_esp_config(self):
        self.addCleanup(self.copy_fat, 0, self.config, "limine/limine.conf")
        self.copy_fat(0, self.loader, "limine/limine.conf")
        with self.assertRaisesRegex(CHECK.ImageError, "limine.conf differs"):
            self.check()

    def test_mismatched_vibra_kernel(self):
        self.addCleanup(self.copy_fat, 1, self.kernel, "kernel.elf")
        self.copy_fat(1, self.loader, "kernel.elf")
        with self.assertRaisesRegex(CHECK.ImageError, "kernel.elf differs"):
            self.check()

    def test_missing_loader(self):
        self.addCleanup(self.copy_fat, 0, self.loader, "EFI/BOOT/BOOTX64.EFI")
        self.run_host("mdel", "-i", self.volume(0), "::/EFI/BOOT/BOOTX64.EFI")
        with self.assertRaisesRegex(CHECK.ImageError, "cannot read.*BOOTX64.EFI"):
            self.check()

    def test_duplicate_vibra_label(self):
        offset = self.starts[2] * 512 + 71
        with self.image.open("r+b") as image:
            image.seek(offset)
            original = image.read(11)
            image.seek(offset)
            image.write(b"VIBRA      ")
        try:
            with self.assertRaisesRegex(CHECK.ImageError, "exactly one VIBRA"):
                self.check()
        finally:
            with self.image.open("r+b") as image:
                image.seek(offset)
                image.write(original)

    def test_truncated_image(self):
        truncated = self.root / "truncated.img"
        with self.image.open("rb") as source, truncated.open("wb") as target:
            target.write(source.read(1024 * 1024))
        with self.assertRaises(CHECK.ImageError):
            self.check(truncated)

    def build_iso(self, broken_kernel=False):
        root = self.root / "iso-root"
        (root / "limine").mkdir(parents=True, exist_ok=True)
        (root / "EFI/BOOT").mkdir(parents=True, exist_ok=True)
        shutil.copyfile(self.loader if broken_kernel else self.kernel, root / "kernel.elf")
        shutil.copyfile(self.config, root / "limine/limine.conf")
        shutil.copyfile(self.loader, root / "EFI/BOOT/BOOTX64.EFI")
        partitions = []
        with self.image.open("rb") as source:
            for index, start in enumerate(self.starts):
                path = self.root / f"partition-{index}.img"
                source.seek(start * 512)
                with path.open("wb") as target:
                    remaining = self.sectors * 512
                    while remaining:
                        data = source.read(min(remaining, CHECK.CHUNK_SIZE))
                        target.write(data)
                        remaining -= len(data)
                partitions.append(path)
        shutil.copyfile(partitions[0], root / "limine/efi.img")
        iso = self.root / ("bad-root.iso" if broken_kernel else "debug.iso")
        self.run_host("xorriso", "-as", "mkisofs", "-e", "limine/efi.img",
                      "-no-emul-boot", "-efi-boot-part", "--efi-boot-image",
                      "--protective-msdos-label", "-append_partition", "2", "0x0c", partitions[1],
                      "-append_partition", "3", "0x0c", partitions[2], "-o", iso, root)
        return iso

    def test_iso_positive(self):
        self.assertTrue(self.check(self.build_iso()))

    def test_iso_mismatched_root_kernel(self):
        with self.assertRaisesRegex(CHECK.ImageError, "ISO /kernel.elf differs"):
            self.check(self.build_iso(broken_kernel=True))


if __name__ == "__main__":
    unittest.main()
