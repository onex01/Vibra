#!/usr/bin/env python3
"""Manage the two authoritative Vibra version lines with Python 3.11+."""

import argparse
from dataclasses import dataclass
from functools import total_ordering
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

if sys.version_info < (3, 11):
    raise SystemExit("Version tool requires Python 3.11 or newer for standard-library TOML support")

import tomllib


RUST_PATH = Path("kernel/src/version.rs")
MANIFEST_PATH = Path("kernel/Cargo.toml")
LOCK_PATH = Path("Cargo.lock")
PACKAGE = "vibra-kernel"
METADATA_COMMAND = "cargo +nightly metadata --offline --format-version 1 > /dev/null"
SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
)
RUST_VERSION = re.compile(
    r'^pub const KERNEL_VERSION: &str = "(?P<version>[^"\r\n]*)";$',
    re.MULTILINE,
)
TABLE_HEADER = re.compile(r"^[ \t]*\[[^\r\n]+\][ \t]*(?:#[^\r\n]*)?\r?$", re.MULTILINE)
PACKAGE_HEADER = re.compile(r"[ \t]*\[package\][ \t]*(?:#[^\r\n]*)?\r?")
MANIFEST_VERSION = re.compile(
    r'''^[ \t]*version[ \t]*=[ \t]*(?P<quote>["'])(?P<version>[^"'\r\n]*)(?P=quote)[ \t]*(?:#[^\r\n]*)?\r?$''',
    re.MULTILINE,
)


class VersionError(Exception):
    """An actionable validation or file error for the command line."""


@total_ordering
@dataclass(frozen=True, eq=False)
class Version:
    major: int
    minor: int
    patch: int
    prerelease: tuple[str, ...] = ()
    build: tuple[str, ...] = ()

    def _compare(self, other):
        if not isinstance(other, Version):
            return NotImplemented
        core = (self.major, self.minor, self.patch)
        other_core = (other.major, other.minor, other.patch)
        if core != other_core:
            return (core > other_core) - (core < other_core)
        if not self.prerelease or not other.prerelease:
            return bool(other.prerelease) - bool(self.prerelease)
        for left, right in zip(self.prerelease, other.prerelease):
            if left == right:
                continue
            left_number, right_number = left.isdigit(), right.isdigit()
            if left_number and right_number:
                return ((len(left), left) > (len(right), right)) - ((len(left), left) < (len(right), right))
            if left_number != right_number:
                return -1 if left_number else 1
            return (left > right) - (left < right)
        return (len(self.prerelease) > len(other.prerelease)) - (len(self.prerelease) < len(other.prerelease))

    def __eq__(self, other):
        result = self._compare(other)
        return NotImplemented if result is NotImplemented else result == 0

    def __lt__(self, other):
        result = self._compare(other)
        return NotImplemented if result is NotImplemented else result < 0


def parse_version(text):
    if not isinstance(text, str):
        raise VersionError("version must be a SemVer string")
    match = SEMVER.fullmatch(text)
    if match is None:
        raise VersionError(f"invalid SemVer {text!r}, expected MAJOR.MINOR.PATCH with optional prerelease and build metadata")
    major, minor, patch, pre, build = match.groups()
    prerelease = tuple(pre.split(".")) if pre else ()
    if any(part.isdigit() and len(part) > 1 and part.startswith("0") for part in prerelease):
        raise VersionError(f"invalid SemVer {text!r}, numeric prerelease identifiers cannot have leading zeroes")
    try:
        return Version(int(major), int(minor), int(patch), prerelease, tuple(build.split(".")) if build else ())
    except ValueError as error:
        raise VersionError("version numeric component exceeds Python's supported integer size") from error


def read_text(path):
    try:
        return path.read_bytes().decode("utf-8")
    except (OSError, UnicodeError) as error:
        raise VersionError(f"cannot read {path} ({error})") from error


def rust_source(text, label):
    matches = list(RUST_VERSION.finditer(text))
    if len(matches) != 1:
        raise VersionError(
            f'{label} must contain exactly one canonical line '
            'pub const KERNEL_VERSION: &str = "VERSION"; with LF line endings, no indentation, extra spaces or trailing comment'
        )
    return matches[0]


def manifest_source(text, label):
    try:
        package = tomllib.loads(text).get("package", {})
    except tomllib.TOMLDecodeError as error:
        raise VersionError(f"invalid TOML in {label} ({error})") from error
    if not isinstance(package, dict) or package.get("name") != PACKAGE or not isinstance(package.get("version"), str):
        raise VersionError(f"{label} must define package.name={PACKAGE!r} and a string package.version")
    headers = list(TABLE_HEADER.finditer(text))
    package_headers = [index for index, header in enumerate(headers) if PACKAGE_HEADER.fullmatch(header.group())]
    if len(package_headers) != 1:
        raise VersionError(f"{label} must contain one explicit [package] table")
    index = package_headers[0]
    start = headers[index].end()
    end = headers[index + 1].start() if index + 1 < len(headers) else len(text)
    matches = list(MANIFEST_VERSION.finditer(text, start, end))
    if len(matches) != 1 or matches[0].group("version") != package["version"]:
        raise VersionError(f"{label} package.version must be one single-line quoted version assignment")
    return matches[0]


def sources(root):
    rust = read_text(root / RUST_PATH)
    manifest = read_text(root / MANIFEST_PATH)
    return (
        (root / RUST_PATH, rust, rust_source(rust, RUST_PATH)),
        (root / MANIFEST_PATH, manifest, manifest_source(manifest, MANIFEST_PATH)),
    )


def current_version(root):
    rust, manifest = sources(root)
    rust_value, manifest_value = (source[2].group("version") for source in (rust, manifest))
    parse_version(rust_value)
    parse_version(manifest_value)
    if rust_value != manifest_value:
        raise VersionError(f"version sources disagree, {RUST_PATH} has {rust_value!r} and {MANIFEST_PATH} has {manifest_value!r}")
    return rust_value


def replace_bytes(path, data):
    """Replace a complete file while retaining its permission bits."""
    descriptor, temporary = tempfile.mkstemp(prefix=".version-", dir=path.parent)
    try:
        with os.fdopen(descriptor, "wb") as output:
            output.write(data)
            output.flush()
            os.fsync(output.fileno())
        os.chmod(temporary, stat.S_IMODE(path.stat().st_mode))
        os.replace(temporary, path)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass


def set_version(root, value):
    parse_version(value)
    updates = []
    for path, text, match in sources(root):
        new_text = text[:match.start("version")] + value + text[match.end("version"):]
        updates.append((path, text.encode("utf-8"), new_text.encode("utf-8")))
    published = []
    try:
        for path, old, new in updates:
            if old != new:
                replace_bytes(path, new)
                published.append((path, old))
    except OSError as error:
        restore_errors = []
        for path, old in reversed(published):
            try:
                replace_bytes(path, old)
            except OSError as restore_error:
                restore_errors.append(f"{path} ({restore_error})")
        suffix = f". Restore failed for {', '.join(restore_errors)}" if restore_errors else ""
        raise VersionError(f"could not update version files ({error}){suffix}") from error


def check_version(root, base=None):
    value = current_version(root)
    try:
        lock = tomllib.loads(read_text(root / LOCK_PATH))
    except tomllib.TOMLDecodeError as error:
        raise VersionError(f"invalid TOML in {LOCK_PATH} ({error})") from error
    packages = lock.get("package", [])
    if not isinstance(packages, list):
        raise VersionError(f"{LOCK_PATH} has no package list")
    matches = [package for package in packages if isinstance(package, dict) and package.get("name") == PACKAGE]
    if len(matches) != 1:
        raise VersionError(f"{LOCK_PATH} must contain exactly one {PACKAGE} package")
    locked = matches[0].get("version")
    parse_version(locked)
    if locked != value:
        raise VersionError(f"{LOCK_PATH} has {locked!r}, expected {value!r}. Run {METADATA_COMMAND}")
    if base is not None:
        if not base or base.startswith("-") or any(character in base for character in "\0\n\r"):
            raise VersionError("base must be a nonempty Git reference")
        try:
            result = subprocess.run(
                ["git", "-C", str(root), "show", "--no-ext-diff", "--no-textconv", f"{base}:{RUST_PATH.as_posix()}"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False,
            )
        except OSError as error:
            raise VersionError(f"cannot run git ({error})") from error
        if result.returncode:
            details = result.stderr.decode("utf-8", errors="replace").strip()
            raise VersionError(f"cannot read KERNEL_VERSION from Git reference {base!r} ({details})")
        try:
            baseline = rust_source(result.stdout.decode("utf-8"), f"{base}/{RUST_PATH}").group("version")
        except UnicodeError as error:
            raise VersionError("base version source is not UTF-8") from error
        if parse_version(value) <= parse_version(baseline):
            raise VersionError(f"version {value!r} must be strictly greater than {baseline!r} from {base!r}")
    return value


def main(argv=None, *, root=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("show", help="show the matching Rust and Cargo package version")
    setting = commands.add_parser("set", help="set both authoritative version lines")
    setting.add_argument("version")
    commands.add_parser("bump", help="increment the patch of a plain stable MAJOR.MINOR.PATCH")
    checking = commands.add_parser("check", help="check sources and Cargo.lock, optionally require an increase")
    checking.add_argument("--base", metavar="REF")
    args = parser.parse_args(argv)
    root = Path(root) if root is not None else Path(__file__).resolve().parent.parent
    try:
        if args.command == "show":
            print(current_version(root))
        elif args.command in ("set", "bump"):
            if args.command == "set":
                value = args.version
            else:
                current = parse_version(current_version(root))
                if current.prerelease or current.build:
                    raise VersionError("bump requires a plain stable MAJOR.MINOR.PATCH. Use set VERSION for a prerelease transition")
                value = f"{current.major}.{current.minor}.{current.patch + 1}"
            set_version(root, value)
            print(f"Version set to {value}")
            print(f"Regenerate Cargo.lock with {METADATA_COMMAND}")
        else:
            value = check_version(root, args.base)
            suffix = f" and increases relative to {args.base}" if args.base is not None else ""
            print(f"Version {value} matches Rust, Cargo.toml and Cargo.lock{suffix}")
    except VersionError as error:
        print(f"Version error — {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
