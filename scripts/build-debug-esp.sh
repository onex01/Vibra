#!/usr/bin/env bash
# Build a self-contained debug ESP as a regular image file.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
image="${1:-}"
size_mb="${2:-64}"
kernel="${KERNEL_ELF:-$repo_root/target/x86_64-unknown-none/debug/vibra}"
limine_dir="${LIMINE_DIR:-$repo_root/limine-bin}"
config="$repo_root/limine-debug.conf"

if (( $# < 1 || $# > 2 )); then
    echo "usage: $0 output.img [size-MiB]" >&2
    exit 2
fi
if ! [[ "$size_mb" =~ ^[0-9]+$ ]]; then
    echo "ESP size must be an integer >= 33 MiB" >&2
    exit 2
fi
# Normalize decimal input without shell arithmetic overflow or octal parsing.
while [[ ${#size_mb} -gt 1 && ${size_mb:0:1} == 0 ]]; do
    size_mb="${size_mb:1}"
done
if (( ${#size_mb} < 2 )) || { (( ${#size_mb} == 2 )) && [[ "$size_mb" < 33 ]]; }; then
    echo "ESP size must be an integer >= 33 MiB" >&2
    exit 2
fi

for tool in truncate mktemp mkfs.fat mmd mcopy mtype cmp mv rm mkdir dirname; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "missing required host command: $tool" >&2
        exit 127
    }
done
for input in "$kernel" "$config" "$limine_dir/BOOTX64.EFI"; do
    if [[ ! -f "$input" ]]; then
        echo "missing required input: $input" >&2
        exit 1
    fi
    if [[ "$image" -ef "$input" ]]; then
        echo "output must not replace an input file: $image" >&2
        exit 1
    fi
done
if [[ -z "$image" || -L "$image" || ( -e "$image" && ! -f "$image" ) ]]; then
    echo "output must be a regular image file: $image" >&2
    exit 1
fi

output_dir="$(dirname -- "$image")"
mkdir -p -- "$output_dir"
temporary="$(mktemp "$output_dir/.vibra-debug-esp.XXXXXX.img")"
trap 'rm -f -- "$temporary"' EXIT
truncate -s "${size_mb}M" "$temporary"
mkfs.fat -F 32 -n VIBRA-ESP "$temporary" >/dev/null
mmd -i "$temporary" ::/EFI ::/EFI/BOOT ::/limine
mcopy -i "$temporary" "$limine_dir/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$temporary" "$config" ::/limine/limine.conf
mcopy -i "$temporary" "$kernel" ::/kernel.elf

# Verify the bytes copied into FAT before atomically publishing the image.
mtype -i "$temporary" ::/EFI/BOOT/BOOTX64.EFI | cmp -- "$limine_dir/BOOTX64.EFI" -
mtype -i "$temporary" ::/limine/limine.conf | cmp -- "$config" -
mtype -i "$temporary" ::/kernel.elf | cmp -- "$kernel" -
mv -fT -- "$temporary" "$image"
echo "Debug ESP ready: $image (${size_mb} MiB, boot-local kernel and configuration)"
