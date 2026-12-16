#!/usr/bin/env python3
"""Run with `bash .ci/run python3 tests/command_registry_qemu.py` after setup."""

import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time


ROOT = Path(__file__).resolve().parents[1]


def run(work):
    image = work / "hdd.img"
    shutil.copyfile(ROOT / "build/hdd.img", image)
    manifest = work / "Cargo.toml"
    manifest.write_text(f'''
[package]
name = "command-registry-boot"
version = "0.0.0"
edition = "2021"
[dependencies]
vibra-kernel = {{ path = "{ROOT / 'kernel'}" }}
[[bin]]
name = "command-registry-boot"
path = "{ROOT / 'tests/command_registry_boot.rs'}"
[profile.dev]
opt-level = 1
panic = "abort"
''')
    # Linker paths are relative to the temporary package, not to the repo.
    (work / "linker.ld").symlink_to(ROOT / "linker.ld")
    target = work / "target"
    shutil.copyfile(ROOT / "Cargo.lock", work / "Cargo.lock")
    subprocess.run([
        "cargo", "+nightly", "build", "--offline", "--manifest-path", str(manifest),
        "--target-dir", str(target), "-Z", "build-std=core,alloc,compiler_builtins",
        "-Z", "build-std-features",
    ], cwd=ROOT, check=True)
    elf = target / "x86_64-unknown-none/debug/command-registry-boot"
    subprocess.run(["mcopy", "-o", "-i", str(image), str(elf), "::/kernel.elf"], check=True)

    serial = work / "serial.log"
    vm = subprocess.Popen([
        os.environ.get("QEMU", "qemu-system-x86_64"), "-m", "256M", "-M", "q35",
        "-display", "none", "-no-reboot", "-serial", f"file:{serial}",
        "-monitor", "stdio",
        "-drive", f"if=pflash,format=raw,file={ROOT / 'OVMF.fd'},readonly=on",
        "-drive", f"file={image},format=raw,snapshot=on",
    ], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)

    def transcript():
        return serial.read_text(errors="replace") if serial.exists() else ""

    def wait_for(marker, timeout=10):
        deadline = time.monotonic() + timeout
        while vm.poll() is None and time.monotonic() < deadline:
            if marker in transcript():
                return
            time.sleep(0.1)
        raise AssertionError(f"missing serial output: {marker!r}")

    def type_line(line):
        keys = {" ": "spc", "-": "minus", "\t": "tab", "\n": "ret"}
        for ch in line + "\n":
            vm.stdin.write(f"sendkey {keys.get(ch, ch)}\n")
            vm.stdin.flush()
            time.sleep(0.08)

    try:
        wait_for("vibra:/>", float(os.environ.get("BOOT_READY_TIMEOUT", "60")))
        type_line("help")
        wait_for("zzalias       registry probe help")
        listing = transcript().split("Available commands:", 1)[1]
        for name in ("echo", "zzprobe", "zzalias"):
            assert len(re.findall(rf"(?m)^  {name} +", listing)) == 1, name
        assert "rejected help" not in listing

        type_line("help zzprobe")
        wait_for("zzprobe - registry probe help")
        type_line("echo --help")
        wait_for("echo - print text to screen")
        type_line("zzpr\t")
        wait_for("REGISTRY original handler")
    except Exception:
        print(transcript()[-12000:])
        raise
    finally:
        vm.terminate()
        try:
            vm.wait(timeout=5)
        except subprocess.TimeoutExpired:
            vm.kill()
            vm.wait()


if __name__ == "__main__":
    with TemporaryDirectory(prefix="vibra-command-registry-") as tmp:
        run(Path(tmp))
    print("command registry QEMU test passed")
