#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
Usage: install-to-disk.sh [--dry-run] <installer-image> <whole-disk-device>

Writes the complete bootable Vibra image to a whole disk, replacing its
partition table and all existing data. The target must be an unmounted disk.
EOF
}

dry_run=0
if [[ "${1:-}" == "--dry-run" ]]; then
    dry_run=1
    shift
fi

if [[ $# -ne 2 ]]; then
    usage
    exit 2
fi

image=$1
target=$2

for tool in realpath lsblk blockdev dd cmp stat grep; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required command: $tool" >&2
        exit 127
    fi
done

if [[ ! -f "$image" || ! -r "$image" ]]; then
    echo "installer image is not a readable regular file: $image" >&2
    exit 1
fi
image="$(realpath -- "$image")"

if [[ ! -b "$target" ]]; then
    echo "target must be an existing block device: $target" >&2
    exit 1
fi
target="$(realpath -- "$target")"

if [[ "$(lsblk -dnro TYPE -- "$target")" != "disk" ]]; then
    echo "target must be a whole disk, not a partition: $target" >&2
    exit 1
fi

if lsblk -nrpo MOUNTPOINT -- "$target" | grep -q '[^[:space:]]'; then
    echo "target disk or one of its partitions is mounted: $target" >&2
    echo "unmount its filesystems and retry" >&2
    exit 1
fi

image_bytes="$(stat -c '%s' -- "$image")"
disk_bytes="$(blockdev --getsize64 "$target")"
if (( image_bytes == 0 || image_bytes > disk_bytes )); then
    echo "image size (${image_bytes} bytes) does not fit target (${disk_bytes} bytes)" >&2
    exit 1
fi

echo "Image:  $image ($image_bytes bytes)"
echo "Target: $target ($disk_bytes bytes)"
echo "This operation replaces the target disk's partition table and destroys all data on it."

if (( dry_run )); then
    echo "Dry run: validation passed; no data was written."
    exit 0
fi

if [[ "$EUID" -ne 0 ]]; then
    echo "run as root (for example, sudo $0 '$image' '$target')" >&2
    exit 1
fi

printf 'Type exactly "ERASE %s" to continue: ' "$target" >&2
IFS= read -r confirmation
if [[ "$confirmation" != "ERASE $target" ]]; then
    echo "confirmation did not match; disk was not modified" >&2
    exit 1
fi

dd if="$image" of="$target" bs=4M iflag=fullblock status=progress conv=fsync
if ! cmp -n "$image_bytes" -- "$image" "$target"; then
    echo "verification failed: target bytes differ from installer image" >&2
    exit 1
fi

blockdev --rereadpt "$target" 2>/dev/null || true
echo "Vibra installer image written and verified on $target."
