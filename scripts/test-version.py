#!/usr/bin/env python3
"""Host tests for version.py. Every mutation targets a temporary repository."""

import importlib.util
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


sys.dont_write_bytecode = True
SCRIPT = Path(__file__).resolve().with_name("version.py")
SPEC = importlib.util.spec_from_file_location("vibra_version_tool", SCRIPT)
TOOL = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = TOOL
SPEC.loader.exec_module(TOOL)
INITIAL = "0.2.0-rc.26.3-dev"


def rust_text(version):
    return (
        "// Preserve the entire file and its codename.\n"
        f'pub const KERNEL_VERSION: &str = "{version}";\n'
        'pub const KERNEL_CODENAME: &str = "Filesystem Integration Dev";\n'
        f'pub const OTHER: &str = "{INITIAL}";\n'
    )


def manifest_text(version):
    return (
        "# Preserve package and dependency fields.\n"
        '[package]\nname = "vibra-kernel"\n'
        f'version = "{version}" # release\nedition = "2021"\n\n'
        '[dependencies]\nspin = "0.9.8"\n\n'
        '[package.metadata]\nversion = "99.0.0"\n'
    )


def lock_text(version):
    return (
        '# Generated fixture, never a workspace Cargo.lock.\nversion = 4\n\n'
        '[[package]]\nname = "other-package"\nversion = "7.8.9"\n\n'
        f'[[package]]\nname = "vibra-kernel"\nversion = "{version}"\n'
    )


class VersionCommandTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="vibra-version-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        (self.root / "scripts").mkdir()
        (self.root / "kernel/src").mkdir(parents=True)
        shutil.copy2(SCRIPT, self.root / "scripts/version.py")
        self.rust = self.root / TOOL.RUST_PATH
        self.manifest = self.root / TOOL.MANIFEST_PATH
        self.lock = self.root / TOOL.LOCK_PATH
        self.rust.write_text(rust_text(INITIAL), encoding="utf-8")
        self.manifest.write_text(manifest_text(INITIAL), encoding="utf-8")
        self.lock.write_text(lock_text(INITIAL), encoding="utf-8")
        (self.root / "unrelated.bin").write_bytes(b"untouched\0\xff")

    def run_tool(self, *arguments, ok=True):
        result = subprocess.run(
            [sys.executable, str(self.root / "scripts/version.py"), *arguments],
            cwd=self.root.parent, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        self.assertEqual(result.returncode == 0, ok, f"{arguments!r}\n{result.stdout}\n{result.stderr}")
        self.assertNotIn("Traceback", result.stderr)
        return result

    def write_version(self, version):
        self.rust.write_text(rust_text(version), encoding="utf-8")
        self.manifest.write_text(manifest_text(version), encoding="utf-8")
        self.lock.write_text(lock_text(version), encoding="utf-8")

    def initialize_git(self):
        if shutil.which("git") is None:
            self.skipTest("git is required for --base tests")
        for arguments in [
            ["init", "--quiet"],
            ["add", "."],
            ["-c", "user.name=Version Test", "-c", "user.email=version@example.invalid", "commit", "--quiet", "-m", "initial fixture"],
        ]:
            subprocess.run(["git", "-C", str(self.root), *arguments], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def snapshot(self):
        return {path.relative_to(self.root): path.read_bytes() for path in self.root.rglob("*") if path.is_file()}

    def test_show_and_check_work_from_another_directory_without_git(self):
        self.assertFalse((self.root / ".git").exists())
        before = self.snapshot()
        self.assertEqual(self.run_tool("show").stdout, INITIAL + "\n")
        self.assertIn(INITIAL, self.run_tool("check").stdout)
        self.assertEqual(self.snapshot(), before)

    def test_set_changes_only_two_version_lines_preserving_codename_lock_and_git_config(self):
        self.initialize_git()
        self.rust.chmod(0o640)
        before = self.snapshot()
        result = self.run_tool("set", "0.2.1")
        self.assertIn(TOOL.METADATA_COMMAND, result.stdout)
        after = self.snapshot()
        self.assertEqual(set(before), set(after))
        changed = {path for path in before if before[path] != after[path]}
        self.assertEqual(changed, {TOOL.RUST_PATH, TOOL.MANIFEST_PATH})
        self.assertEqual(self.rust.read_text(), rust_text(INITIAL).replace(f'KERNEL_VERSION: &str = "{INITIAL}"', 'KERNEL_VERSION: &str = "0.2.1"'))
        self.assertEqual(self.manifest.read_text(), manifest_text(INITIAL).replace(f'version = "{INITIAL}"', 'version = "0.2.1"', 1))
        self.assertEqual(stat.S_IMODE(self.rust.stat().st_mode), 0o640)
        self.assertEqual(self.run_tool("show").stdout, "0.2.1\n")
        self.assertIn("Cargo.lock", self.run_tool("check", ok=False).stderr)

    def test_set_preserves_cargo_crlf_and_manifest_quote_style(self):
        text = manifest_text(INITIAL).replace(f'version = "{INITIAL}"', f"version = '{INITIAL}'", 1)
        self.manifest.write_bytes(text.replace("\n", "\r\n").encode())
        rust_before, manifest_before = self.rust.read_bytes(), self.manifest.read_bytes()
        self.run_tool("set", "1.0.0+build.01")
        self.assertEqual(self.rust.read_bytes(), rust_before.replace(f'KERNEL_VERSION: &str = "{INITIAL}"'.encode(), b'KERNEL_VERSION: &str = "1.0.0+build.01"'))
        self.assertEqual(self.manifest.read_bytes(), manifest_before.replace(INITIAL.encode(), b"1.0.0+build.01", 1))

    def test_rust_crlf_is_rejected_without_mutation(self):
        self.rust.write_bytes(rust_text(INITIAL).replace("\n", "\r\n").encode())
        before = self.snapshot()
        for command in [("show",), ("check",), ("set", "0.2.1"), ("bump",)]:
            result = self.run_tool(*command, ok=False)
            self.assertIn("canonical line", result.stderr)
            self.assertIn("LF line endings", result.stderr)
            self.assertEqual(self.snapshot(), before)

    def test_set_repairs_source_mismatch_and_does_not_touch_lock(self):
        self.manifest.write_text(manifest_text("0.1.0"))
        locked = self.lock.read_bytes()
        self.run_tool("set", "0.2.1")
        self.assertEqual(self.run_tool("show").stdout, "0.2.1\n")
        self.assertEqual(self.lock.read_bytes(), locked)

    def test_stable_bump_advances_only_patch(self):
        self.write_version("1.9.99")
        locked = self.lock.read_bytes()
        self.run_tool("bump")
        self.assertEqual(self.run_tool("show").stdout, "1.9.100\n")
        self.assertEqual(self.lock.read_bytes(), locked)

    def test_bump_rejects_prerelease_and_build_metadata_without_mutation(self):
        for version in [INITIAL, "1.2.3-rc.1", "1.2.3+build.1"]:
            with self.subTest(version=version):
                self.write_version(version)
                before = self.snapshot()
                self.assertIn("plain stable", self.run_tool("bump", ok=False).stderr)
                self.assertEqual(self.snapshot(), before)

    def test_show_and_check_reject_mismatched_sources(self):
        self.manifest.write_text(manifest_text("0.3.0"))
        for command in ["show", "check", "bump"]:
            self.assertIn("sources disagree", self.run_tool(command, ok=False).stderr)

    def test_check_validates_lock_version_missing_duplicate_and_malformed_records(self):
        records = [
            lock_text("9.9.9"),
            'version = 4\n',
            lock_text(INITIAL) + f'\n[[package]]\nname="vibra-kernel"\nversion="{INITIAL}"\n',
            lock_text("not-semver"),
            'invalid toml\n',
        ]
        for record in records:
            with self.subTest(record=record):
                self.lock.write_text(record)
                self.run_tool("check", ok=False)
        self.lock.unlink()
        self.assertIn("Cargo.lock", self.run_tool("check", ok=False).stderr)

    def test_invalid_set_versions_leave_every_file_unchanged(self):
        for version in [
            "", "v1.2.3", "1.2", "1.2.3.4", "01.2.3", "1.02.3", "1.2.03", "-1.2.3", "+1.2.3",
            "1.2.3-", "1.2.3+", "1.2.3-rc..1", "1.2.3-a+", "1.2.3+build..a", "1.2.3-01", "1.2.3-rc.01",
            "1.2.3 rc", " 1.2.3", "1.2.3\n", "1.2.3-α", "１.2.3",
        ]:
            with self.subTest(version=version):
                before = self.snapshot()
                self.run_tool("set", version, ok=False)
                self.assertEqual(self.snapshot(), before)

    def test_check_base_rejects_repeat_decrease_and_metadata_only_change(self):
        self.write_version("1.2.3")
        self.initialize_git()
        before = self.snapshot()
        self.assertIn("strictly greater", self.run_tool("check", "--base", "HEAD", ok=False).stderr)
        self.assertEqual(self.snapshot(), before)
        for version in ["1.2.2", "1.1.99", "0.9.9", "1.2.3-rc.1", "1.2.3+new-build"]:
            with self.subTest(version=version):
                self.write_version(version)
                self.assertIn("strictly greater", self.run_tool("check", "--base", "HEAD", ok=False).stderr)
        self.write_version("1.2.4")
        self.run_tool("check", "--base", "HEAD")

    def test_check_base_accepts_current_rc_to_next_stable_patch(self):
        self.initialize_git()
        self.write_version("0.2.1")
        self.run_tool("check", "--base", "HEAD")

    def test_semver_prerelease_to_same_core_stable_is_an_increase(self):
        self.write_version("1.2.3-rc.9")
        self.initialize_git()
        self.write_version("1.2.3")
        self.run_tool("check", "--base", "HEAD")

    def test_bad_git_reference_has_a_readable_error_and_no_writes(self):
        self.initialize_git()
        self.write_version("0.2.1")
        for reference in ["does-not-exist", "--help", "", "HEAD\nHEAD"]:
            with self.subTest(reference=reference):
                before = self.snapshot()
                self.run_tool("check", "--base", reference, ok=False)
                self.assertEqual(self.snapshot(), before)

    def test_noncanonical_rust_format_and_inline_comments_are_rejected_without_mutation(self):
        canonical = f'pub const KERNEL_VERSION: &str = "{INITIAL}";'
        invalid_lines = [
            " " + canonical,
            "\t" + canonical,
            canonical.replace("pub const", "pub  const"),
            canonical.replace("VERSION:", "VERSION :"),
            canonical.replace("&str =", "&str="),
            canonical + " ",
            canonical + "\t",
            canonical + " // release",
            canonical + " /* release */",
        ]
        for line in invalid_lines:
            with self.subTest(line=line):
                self.rust.write_text(rust_text(INITIAL).replace(canonical, line))
                before = self.snapshot()
                for command in [("show",), ("check",), ("set", "0.2.1"), ("bump",)]:
                    result = self.run_tool(*command, ok=False)
                    self.assertIn("canonical line", result.stderr)
                    self.assertIn('pub const KERNEL_VERSION: &str = "VERSION";', result.stderr)
                    self.assertEqual(self.snapshot(), before)

    def test_malformed_or_ambiguous_source_does_not_partially_update(self):
        for bad_manifest in [
            '[package]\nname="vibra-kernel"\nversion = 12\n',
            '[package]\nname="other"\nversion="1.2.3"\n',
            '[package]\nname="vibra-kernel"\nversion="1.2.3"\nversion="1.2.4"\n',
            'broken toml',
        ]:
            self.manifest.write_text(bad_manifest)
            before = self.snapshot()
            self.run_tool("set", "0.2.1", ok=False)
            self.assertEqual(self.snapshot(), before)
        self.manifest.write_text(manifest_text(INITIAL))
        self.rust.write_text(rust_text(INITIAL) + f'pub const KERNEL_VERSION: &str = "{INITIAL}";\n')
        before = self.snapshot()
        self.run_tool("set", "0.2.1", ok=False)
        self.assertEqual(self.snapshot(), before)

    def test_second_file_failure_restores_the_first_file(self):
        before = self.snapshot()
        replace = TOOL.replace_bytes
        calls = 0

        def failing_replace(path, data):
            nonlocal calls
            calls += 1
            if calls == 2:
                raise OSError("injected second-file failure")
            replace(path, data)

        with mock.patch.object(TOOL, "replace_bytes", side_effect=failing_replace):
            with self.assertRaisesRegex(TOOL.VersionError, "injected second-file failure"):
                TOOL.set_version(self.root, "0.2.1")
        self.assertEqual(self.snapshot(), before)


class SemverTests(unittest.TestCase):
    def test_standard_prerelease_order_and_build_metadata(self):
        versions = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.1", "1.1.0", "2.0.0"]
        parsed = [TOOL.parse_version(version) for version in versions]
        for left, right in zip(parsed, parsed[1:]):
            self.assertLess(left, right)
        self.assertEqual(TOOL.parse_version("1.0.0+001"), TOOL.parse_version("1.0.0+another-build"))
        for version in ["0.0.0", "1.2.3-0", "1.2.3-rc.26.3-dev", "1.2.3-a-b.9+build.001", "1.2.3--"]:
            TOOL.parse_version(version)

    def test_large_numeric_prerelease_is_compared_without_integer_overflow(self):
        self.assertLess(TOOL.parse_version("1.0.0-" + "9" * 5000), TOOL.parse_version("1.0.0-" + "1" * 5001))


if __name__ == "__main__":
    unittest.main()
