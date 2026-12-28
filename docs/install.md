# Installing Vibra to a disk

`make install-usb-image` creates `build/vibra-installer.img`, a bootable UEFI
GPT image containing `VIBRA-ESP`, `VIBRA` (kernel), and `VIBRALOG` partitions.
The target image path must not already exist.

For a compact UEFI installer ISO, use:

```sh
make install-iso
```

This creates `build/vibra-installer.iso` from a release kernel. Override the
output with `INSTALL_ISO_IMAGE=build/another-name.iso`; an existing file is
never overwritten. The ISO boots Vibra in UEFI mode and keeps logs in RAM.
It does not install anything on boot. For whole-disk installation, use the
raw GPT image below. See the [hardware test instructions](hardware/rc26-acceptance.md).

To write the whole image to a removable disk, first inspect device names with
`lsblk`, then validate the intended target without writing:

```sh
./scripts/install-to-disk.sh --dry-run build/vibra-installer.img /dev/sdX
```

When the image and target are correct, run:

```sh
sudo ./scripts/install-to-disk.sh build/vibra-installer.img /dev/sdX
```

The script accepts only a whole block disk, rejects mounted target partitions,
requires the image to fit, and asks for the exact confirmation `ERASE
/dev/sdX`. It writes the entire image, synchronizes it, then compares the
written image-length prefix byte-for-byte. All existing target data and its
partition table are destroyed. The unused remainder of a larger target disk
is left untouched. The image is UEFI-only; BIOS boot from this GPT layout is
not provided.

The equivalent Make target builds the image and invokes the same guarded
writer:

```sh
make install-to-disk INSTALL_TARGET=/dev/sdX
```

Review `INSTALL_TARGET` carefully. Never substitute a partition path such as
`/dev/sdX1` or a disk containing data you need.
