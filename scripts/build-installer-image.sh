#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
image="${1:-$repo_root/build/vibra-installer.img}"

if [[ "$image" != /* ]]; then
    image="$repo_root/$image"
fi
if [[ -e "$image" ]]; then
    echo "refusing to overwrite existing installer image: $image" >&2
    exit 1
fi

mkdir -p "$(dirname "$image")"
USB_DEBUG_IMAGE="$image" USB_DEBUG_OVERWRITE=0 \
    make -C "$repo_root" usb-debug USB_DEBUG_IMG="$image"

if [[ ! -s "$image" ]]; then
    echo "installer image was not created: $image" >&2
    exit 1
fi

echo "Bootable Vibra UEFI installer image created: $image"
echo "Partitions: VIBRA-ESP (Limine), VIBRA (kernel), VIBRALOG (logs)."
echo "The image was not written to a physical device."
