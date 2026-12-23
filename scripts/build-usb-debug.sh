#!/usr/bin/env bash
# build-usb-debug.sh — загрузочная флешка с отдельными разделами для ядра и лога.
#
# Раскладка (GPT, UEFI):
#   1. VIBRA-ESP  — FAT32: Limine (BOOTX64.EFI) + limine.conf
#   2. VIBRA      — FAT32: kernel.elf (Limine грузит его как boot(2):/kernel.elf)
#   3. VIBRALOG   — FAT32: пустой /VIBRA.LOG (ядро допишет)
#
# Ядро ищет раздел по метке тома (BPB 0x47), а не по номеру: метка VIBRALOG
# и есть второе «согласие» на запись (первое — feature boot-log-to-usb).
#
# BIOS-загрузка для GPT-образа не поддерживается (нужен отдельный BIOS boot
# раздел); ThinkPad T450 грузится в UEFI-режиме.
#
# Запись на флешку: sudo dd if=build/vibra-usb-debug.img of=/dev/sdX bs=4M status=progress
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
build_dir="$repo_root/build"
size_mb="${USB_DEBUG_SIZE_MB:-256}"
esp_mb="${USB_DEBUG_ESP_MB:-64}"
kernel_mb="${USB_DEBUG_KERNEL_MB:-64}"
image="${USB_DEBUG_IMAGE:-$build_dir/vibra-usb-debug.img}"
limine_dir="${LIMINE_DIR:-$repo_root/limine-bin}"
kernel="${KERNEL_ELF:-$repo_root/target/x86_64-unknown-none/debug/vibra}"

esp_start=2048

if [[ "$image" != /* ]]; then
    image="$repo_root/$image"
fi

for tool in truncate sfdisk dd mkfs.fat mmd mcopy mdir; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required host command: $tool" >&2
        exit 127
    fi
done

for file in "$kernel" "$repo_root/limine-debug.conf" "$limine_dir/BOOTX64.EFI"; do
    if [[ ! -f "$file" ]]; then
        echo "missing required file: $file (run make kernel && ./build.sh setup first)" >&2
        exit 1
    fi
done

if (( esp_mb < 33 )); then
    echo "USB_DEBUG_ESP_MB must be >= 33 (FAT32 minimum)" >&2
    exit 2
fi
if (( kernel_mb < 33 )); then
    echo "USB_DEBUG_KERNEL_MB must be >= 33 (FAT32 minimum)" >&2
    exit 2
fi
if (( size_mb < esp_mb + kernel_mb + 64 )); then
    echo "USB_DEBUG_SIZE_MB must be at least ESP + VIBRA + 64 MiB" >&2
    exit 2
fi

mkdir -p "$build_dir" "$(dirname "$image")"
if [[ -e "$image" && "${USB_DEBUG_OVERWRITE:-0}" != "1" ]]; then
    echo "refusing to overwrite existing image: $image" >&2
    echo "choose USB_DEBUG_IMAGE=... or set USB_DEBUG_OVERWRITE=1" >&2
    exit 1
fi
if [[ "${USB_DEBUG_OVERWRITE:-0}" == "1" ]]; then rm -f "$image"; fi

esp_sectors=$((esp_mb * 2048))
kernel_start=$((esp_start + esp_sectors))
kernel_sectors=$((kernel_mb * 2048))
log_start=$((kernel_start + kernel_sectors))
log_sectors=$((size_mb * 2048 - log_start - 34))

esp_image="$(mktemp "$build_dir/usb-debug-esp.XXXXXX.img")"
kernel_image="$(mktemp "$build_dir/usb-debug-kernel.XXXXXX.img")"
log_image="$(mktemp "$build_dir/usb-debug-log.XXXXXX.img")"
trap 'rm -f "$esp_image" "$kernel_image" "$log_image"' EXIT

image_tmp="$(mktemp "$(dirname "$image")/.vibra-usb.XXXXXX.img")"
trap 'rm -f "$esp_image" "$kernel_image" "$log_image" "$image_tmp"' EXIT

echo "==> Creating GPT image ($size_mb MiB: ESP ${esp_mb} + VIBRA ${kernel_mb} + VIBRALOG)"
truncate -s "${size_mb}M" "$image_tmp"
printf 'label: gpt\nunit: sectors\nfirst-lba: %s\n\nstart=%s, size=%s, type=U, name="VIBRA-ESP"\nstart=%s, size=%s, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="VIBRA"\nstart=%s, size=%s, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="VIBRALOG"\n' \
    "$esp_start" "$esp_start" "$esp_sectors" "$kernel_start" "$kernel_sectors" "$log_start" "$log_sectors" \
    | sfdisk --wipe always "$image_tmp" >/dev/null

echo "==> Building EFI System Partition (Limine)"
dd if=/dev/zero of="$esp_image" bs=512 count="$esp_sectors" status=none
mkfs.fat -F 32 -n VIBRA-ESP "$esp_image" >/dev/null
mmd -i "$esp_image" ::/EFI ::/EFI/BOOT ::/limine
mcopy -o -i "$esp_image" "$limine_dir/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
mcopy -o -i "$esp_image" "$repo_root/limine-debug.conf" ::/limine/limine.conf
dd if="$esp_image" of="$image_tmp" bs=512 seek="$esp_start" conv=notrunc status=none

echo "==> Building VIBRA partition (kernel)"
dd if=/dev/zero of="$kernel_image" bs=512 count="$kernel_sectors" status=none
mkfs.fat -F 32 -n VIBRA "$kernel_image" >/dev/null
mcopy -o -i "$kernel_image" "$kernel" ::/kernel.elf
mcopy -o -i "$kernel_image" "$repo_root/limine-debug.conf" ::/limine.conf
dd if="$kernel_image" of="$image_tmp" bs=512 seek="$kernel_start" conv=notrunc status=none

echo "==> Building VIBRALOG partition"
dd if=/dev/zero of="$log_image" bs=512 count="$log_sectors" status=none
mkfs.fat -F 32 -n VIBRALOG "$log_image" >/dev/null
# Пустой файл: ядро дописывает его и публикует реальный размер.
: > "$build_dir/empty.log"
mcopy -i "$log_image" "$build_dir/empty.log" ::/VIBRA.LOG
rm -f "$build_dir/empty.log"
dd if="$log_image" of="$image_tmp" bs=512 seek="$log_start" conv=notrunc status=none
sfdisk --verify "$image_tmp"
mdir -i "$image_tmp@@$((esp_start * 512))" ::/limine >/dev/null
mdir -i "$image_tmp@@$((kernel_start * 512))" ::/ >/dev/null
mdir -i "$image_tmp@@$((log_start * 512))" ::/ | sed 's/^/    /'

mv -n "$image_tmp" "$image"
if [[ -e "$image_tmp" ]]; then echo "refusing to replace concurrently-created image: $image" >&2; exit 1; fi

echo
echo "USB debug image ready: $image"
echo "  ESP:      offset $((esp_start * 512)) bytes, label VIBRA-ESP"
echo "  VIBRA:    offset $((kernel_start * 512)) bytes, label VIBRA"
echo "  VIBRALOG: offset $((log_start * 512)) bytes, label VIBRALOG"
echo "Image only; no physical device was modified. Verify the target carefully before flashing."
echo "Read the log afterwards: scripts/read-boot-log.sh /dev/sdX"
echo "No physical device was modified."
