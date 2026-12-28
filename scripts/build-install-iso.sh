#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
image="${1:-$repo_root/build/vibra-installer.iso}"
kernel="${KERNEL_ELF:-$repo_root/target/x86_64-unknown-none/release/vibra}"
limine_dir="${LIMINE_DIR:-$repo_root/limine-bin}"

if [[ "$image" != /* ]]; then image="$repo_root/$image"; fi

for tool in xorriso mktemp cp mkdir rm chmod ln; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "missing required host command: $tool" >&2
        exit 127
    }
done

if [[ -e "$image" ]]; then
    echo "refusing to overwrite existing installer ISO: $image" >&2
    exit 1
fi

for file in "$kernel" "$repo_root/limine.conf" "$limine_dir/BOOTX64.EFI" \
    "$limine_dir/limine-uefi-cd.bin"; do
    if [[ ! -f "$file" ]]; then
        echo "missing required file: $file" >&2
        exit 1
    fi
done

output_dir="$(dirname -- "$image")"
mkdir -p "$output_dir"
work_dir="$(mktemp -d "$output_dir/.vibra-installer.XXXXXX")"
trap 'rm -rf -- "$work_dir"' EXIT
root="$work_dir/root"
image_tmp="$work_dir/installer.iso"

mkdir -p "$root/EFI/BOOT" "$root/limine"
cp "$kernel" "$root/kernel.elf"
cp "$repo_root/limine.conf" "$root/limine/limine.conf"
cp "$limine_dir/BOOTX64.EFI" "$root/EFI/BOOT/BOOTX64.EFI"
cp "$limine_dir/limine-uefi-cd.bin" "$root/limine/limine-uefi-cd.bin"

xorriso -as mkisofs \
    -iso-level 3 \
    -V VIBRA_INSTALL \
    -e limine/limine-uefi-cd.bin \
    -no-emul-boot \
    -efi-boot-part \
    --efi-boot-image \
    -o "$image_tmp" \
    "$root" >/dev/null

chmod 644 "$image_tmp"
ln -T -- "$image_tmp" "$image"

echo "Vibra UEFI installer ISO created: $image"
ls -lh "$image"
