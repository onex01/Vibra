#!/usr/bin/env bash
# Build and verify the exact no-serial ISO artifact end-to-end.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$PATH:/usr/sbin:/sbin"
image="${1:-$repo_root/build/vibra-debug-noserial.iso}"

if [[ ! -f "$image" ]]; then
    echo "missing debug ISO: $image (run make iso-debug-noserial)" >&2
    exit 1
fi

for tool in xorriso dd mtype fsck.fat timeout; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required tool: $tool" >&2
        exit 127
    fi
done

work="$repo_root/build/iso-debug-noserial-test"
mkdir -p "$work"
trap 'rm -f "$work/boot.iso" "$work/limine.conf" "$work/qemu-serial.log"' EXIT

# Extract the actual config embedded in the ISO, rather than silently testing
# the checked-out config file or a similarly named disk image.
xorriso -osirrox on -indev "$image" -extract /limine/limine.conf "$work/limine.conf" \
    >"$work/xorriso.log" 2>&1
if ! grep -Eq '^[[:space:]]*cmdline:[[:space:]]*log=vibralog([[:space:]]|$)' "$work/limine.conf"; then
    echo "embedded Limine config does not explicitly request log=vibralog" >&2
    cat "$work/limine.conf" >&2
    exit 1
fi

# Boot and write against a disposable copy of the exact hybrid ISO. This
# exercises the actual appended GPT/FAT32 partition and cannot modify the
# release artifact.
cp --sparse=always "$image" "$work/boot.iso"
report="$work/system-area.txt"
xorriso -indev "$work/boot.iso" -report_system_area plain >"$report" 2>&1
mapfile -t partition_starts < <(
    sed -n 's/^GPT start and size : *[0-9][0-9]* *\([0-9][0-9]*\) .*/\1/p' "$report"
)
log_offset=""
for start in "${partition_starts[@]}"; do
    dd if="$work/boot.iso" of="$work/boot-sector.bin" bs=512 \
        skip="$start" count=1 status=none
    label="$(dd if="$work/boot-sector.bin" bs=1 skip=71 count=11 status=none \
        | tr -d '\000')"
    if [[ "$label" == "VIBRALOG   " ]]; then
        log_offset=$((start * 512))
        break
    fi
done
if [[ -z "$log_offset" ]]; then
    echo "could not find the appended VIBRALOG FAT32 partition in the ISO" >&2
    cat "$report" >&2
    exit 1
fi

timeout --signal=TERM --kill-after=5s "${DEBUG_IMAGE_TIMEOUT:-120}s" \
    "${QEMU:-qemu-system-x86_64}" -m 512M \
    -serial "file:$work/qemu-serial.log" -monitor none -display none \
    -drive if=pflash,format=raw,file="$repo_root/OVMF.fd",readonly=on \
    -drive "file=$work/boot.iso,format=raw" -M q35 -no-reboot \
    >/dev/null 2>"$work/qemu-stderr.log" || true

if ! mtype -i "$work/boot.iso@@$log_offset" ::/VIBRA.LOG > "$work/VIBRA.LOG"; then
    echo "kernel did not create /VIBRA.LOG" >&2
    tail -80 "$work/qemu-serial.log" >&2 || true
    exit 1
fi
for marker in '[BOOT]' 'Step 4' 'Step 9' 'writing logs to VIBRALOG'; do
    if ! grep -Fq "$marker" "$work/VIBRA.LOG"; then
        echo "VIBRA.LOG is missing marker: $marker" >&2
        tail -80 "$work/qemu-serial.log" >&2 || true
        exit 1
    fi
done
dd if="$work/boot.iso" of="$work/log-partition.img" bs=512 \
    skip="$((log_offset / 512))" count=98304 status=none
fsck.fat -n "$work/log-partition.img"
echo "noserial ISO VIBRALOG test passed: $image"
