---
name: Vibra Filesystems
description: Work on Vibra filesystem and block-layer code — ext2/3/4, FAT32, NTFS, MBR/EBR/GPT, 4Kn, debug images and filesystem tests.
---

# Vibra Filesystems

## Units contract

- `DiskIo::read(sector, buf)` always uses **512-byte units**, even on 4Kn.
- `DiskIo::read_lba(lba, buf)` uses **device logical blocks**
  (`sector_size()`: 512 or 4096).
- `PartitionDisk::offset/sectors` are always 512-byte units.
- GPT stores LBA in device blocks; convert with `ss / 512` before creating a
  `Partition`.

Violating this contract makes a partition window drift (on 4Kn it lands 8×
further) and the FS reads as `unknown`.

## Drivers

| File | Supports | Write |
|---|---|---|
| `fs/fat32.rs` | FAT32, LFN, mkdir/rmdir | yes (`new_rw`, explicit `rw`) |
| `fs/ext2.rs` | ext2, ext3, ext4 (extents, 64bit, flex_bg, dir_index, metadata_csum) | no |
| `fs/ntfs.rs` | NTFS read via MFT/index | no |
| `fs/partition.rs` | MBR + EBR chain + GPT CRC | — |
| `fs/blockdev.rs` | sda/sdb + sr0 ATAPI registration | — |

ext4 rules:

- Reject unsupported incompat features (`inline_data`, `encrypt`, `bigalloc`,
  `meta_bg`, `compression`) with `FsError::NotSupported`.
- Never report a successful mount if the root inode cannot be read.
- Extent leaf/index entries are 12 bytes; header magic is `0xF30A`.
- 64bit group descriptors are `s_desc_size` bytes, inode table high half at
  offset `0x28`.
- htree directories are safe to scan linearly: fake dirents have `inode = 0`.

## Tests

```sh
make file-operations-test edit-test # VFS, FAT32, отказ и отмена
make foreign-disk-test             # посторонние образы неизменны
make fs-test          # FAT32/ext2/ext4/NTFS + MBR via serial
make debug-image-test # 3-partition USB image, VIBRALOG write-back
make iso-debug-test   # persisted log, isolated ESP and full ISO over xHCI USB
```

`scripts/qemu-fs-test.sh` creates images with `mkfs.fat`, `mke2fs -t ext2`,
`mke2fs -t ext4` (default extents/64bit/metadata_csum), `mkntfs` and `sfdisk`.

## Debug images

`make usb-debug` creates a GPT with `VIBRA-ESP`, `VIBRA` and `VIBRALOG`.
`make iso-debug` → hybrid ISO with appended `VIBRA` and `VIBRALOG`.
Limine loads the kernel via `boot():/kernel.elf`. The FAT32 ESP contains
`EFI/BOOT/BOOTX64.EFI`, `limine/limine.conf` and `kernel.elf`.
`scripts/build-debug-esp.sh` creates it with a default size of 64 MiB.
Use `DEBUG_ESP_MB` for ISO images and `USB_DEBUG_ESP_MB` for USB images.
VIBRA stores an additional kernel/configuration copy. ISO9660 copies remain
available for BIOS/CD. Builders run `scripts/check-debug-boot-image.py`
to compare the finished payload against the expected files.
`make iso-debug-test` also boots the exact ESP without VIBRA or ISO9660,
then the complete image over xHCI USB through `qemu-debug-boot-test.py`.
This test requires serial output and leaves the source artifact unchanged.
Rebuild and reflash the test image after changing the boot layout. QEMU
results do not establish physical firmware compatibility.
Для debug нужен `log=vibralog`. CD/DVD доступен только для чтения.
По умолчанию оба журнала остаются в RAM. В `fs/operations.rs` публикация
замены происходит после полной записи. `create` не усекает существующий файл.
