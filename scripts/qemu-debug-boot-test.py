#!/usr/bin/env python3
"""Boot the exact debug ESP alone and the complete image over xHCI USB."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
ESP_TYPE = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def boot_case(name, image, readonly):
    log = ROOT / "build" / ("debug-boot-" + name + ".log")
    errors = log.with_suffix(".stderr")
    heartbeat = log.with_suffix(".debugcon")
    log.write_bytes(b"")
    heartbeat.write_bytes(b"")
    timeout = int(os.environ.get("DEBUG_BOOT_TIMEOUT", "90"))
    command = [
        os.environ.get("QEMU", "qemu-system-x86_64"),
        "-m", "512M", "-M", "q35", "-display", "none", "-monitor", "none",
        "-serial", "file:" + str(log), "-no-reboot",
        "-debugcon", "file:" + str(heartbeat), "-global", "isa-debugcon.iobase=0xe9",
        "-drive", "if=pflash,format=raw,readonly=on,file=" + str(ROOT / "OVMF.fd"),
        "-device", "qemu-xhci,id=bootxhci",
        "-drive", "if=none,id=bootdisk,format=raw,file=" + str(image)
        + (",readonly=on" if readonly else ""),
        "-device", "usb-storage,drive=bootdisk,bus=bootxhci.0,bootindex=1",
    ]
    print("Booting " + name + " over xHCI USB", flush=True)
    with errors.open("wb") as error_stream:
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=error_stream)
        try:
            deadline = time.monotonic() + timeout
            ready_at = None
            ready_heartbeats = None
            while time.monotonic() < deadline:
                text = log.read_text(errors="replace")
                if process.poll() is not None:
                    raise RuntimeError(name + " exited before boot acceptance")
                if "KERNEL PANIC" in text or "[FATAL]" in text:
                    raise RuntimeError(name + " reported a fatal boot error")
                markers = ("[BOOT] Step 1: serial OK", "[VMM] Initialization complete!",
                           "vibra:/>")
                if all(marker in text for marker in markers):
                    if ready_at is None:
                        ready_at = time.monotonic()
                        ready_heartbeats = heartbeat.read_bytes().count(b"[HEARTBEAT]")
                    current = heartbeat.read_bytes().count(b"[HEARTBEAT]")
                    if time.monotonic() - ready_at >= 3 and current >= ready_heartbeats + 2:
                        print("PASS " + name + " reached shell with continuing heartbeats", flush=True)
                        return
                time.sleep(0.25)
            raise RuntimeError(name + " did not reach shell within " + str(timeout) + " seconds")
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            print("Boot log " + str(log), flush=True)


def main():
    if len(sys.argv) != 2:
        raise ValueError("usage: qemu-debug-boot-test.py DEBUG_IMAGE")
    image = Path(sys.argv[1]).resolve(strict=True)
    if not image.is_file():
        raise ValueError("expected a regular image file")
    table = json.loads(subprocess.check_output(["sfdisk", "--json", str(image)]))["partitiontable"]
    if table.get("sectorsize") != 512:
        raise ValueError("test requires a 512-byte-sector image")
    esps = [part for part in table["partitions"]
            if part["type"].lower() == ESP_TYPE]
    if len(esps) != 1:
        raise ValueError("expected exactly one ESP")
    esp = esps[0]
    original_hash = sha256(image)
    with tempfile.TemporaryDirectory(prefix="debug-boot-", dir=ROOT / "build") as temporary:
        work = Path(temporary)
        isolated = work / "esp-only.img"
        # A new GPT wraps the exact original FAT payload. VIBRA and ISO9660
        # are deliberately absent, so a global fslabel lookup cannot succeed.
        with isolated.open("wb") as output:
            output.truncate((2048 + esp["size"] + 2048) * 512)
        layout = "label: gpt\nunit: sectors\n\nstart=2048, size=" + str(esp["size"]) + ", type=U\n"
        subprocess.run(["sfdisk", str(isolated)], input=layout.encode(),
                       stdout=subprocess.DEVNULL, check=True)
        with image.open("rb") as source, isolated.open("r+b") as output:
            source.seek(esp["start"] * 512)
            output.seek(2048 * 512)
            remaining = esp["size"] * 512
            while remaining:
                chunk = source.read(min(1024 * 1024, remaining))
                if not chunk:
                    raise ValueError("truncated ESP in source image")
                output.write(chunk)
                remaining -= len(chunk)
        try:
            boot_case("esp-only", isolated, True)
            complete = work / "complete.img"
            shutil.copyfile(image, complete)
            boot_case("complete-usb", complete, False)
        finally:
            if sha256(image) != original_hash:
                raise RuntimeError("source artifact changed during boot tests")
    print("Debug USB boot regression passed, original artifact unchanged")


if __name__ == "__main__":
    os.environ["PATH"] = os.environ.get("PATH", "") + ":/usr/sbin:/sbin"
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit("debug boot test failed: " + str(error))
