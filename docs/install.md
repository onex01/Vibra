# Installing Vibra to a disk

## Install from the Vibra shell to an existing FAT32 volume

Build with make install-iso and boot the resulting UEFI ISO. Use a trusted
source. The installer checks basic ELF and MZ signatures and compares both
copies byte for byte. It does not authenticate the binaries. Use disks to
identify the CD and a backed-up FAT32 EFI System Partition with a nonzero
volume ID. Replace the device names below with the ones on your machine.

    disks
    mount /src iso9660 sr0
    mount /dst fat32 sda1 rw
    hostname workstation
    config dns 10.0.2.3
    install /src /dst
    umount /dst

The source can also be one read-only FAT32 mount containing /kernel.elf and
/EFI/BOOT/BOOTX64.EFI. Both files must be on the same source volume. The
three-partition diagnostic USB layout separates them. The target must be
an exact writable FAT32 mount. The command leaves partition tables, format
and UEFI NVRAM alone. It uses the fallback boot path. Firmware must support
booting that volume. It refuses existing kernel, settings, fallback loader
or conflicting Limine configuration files before writing. Other existing
files and directories are retained. Boot the target without the ISO after
successful verification and unmount.

Each file is staged independently, flushed and read back. The EFI loader is
published last. Cancellation, power loss or a disk error can leave a partial
installation. Check the filesystem and inspect /kernel.elf, /VIBRA.CFG,
/limine/limine.conf and /EFI/BOOT/BOOTX64.EFI before retrying. There is no
multi-file rollback or automatic overwrite of another bootloader.

### Saving changes on the installed system

    config show
    hostname lab
    config dns 10.0.2.3
    mount /dst fat32 sda1 rw
    config save /dst
    umount /dst

The installer saves six effective text configuration files from /etc. They cover
hostname, network and configured DNS, netlog, SSH, mounts and account metadata.
See [configuration.md](configuration.md) for editing and apply commands. Later
changes stay in RAM until saved explicitly. Use config reload /dst to read from a
mounted FAT32 volume, including a read-only mount. Use config reset to return
to the defaults in memory. The hostname is one ASCII label of 1–63 letters,
digits or internal hyphens. The DNS address must be unicast. The shell prompt
still reads vibra. The hostname command reads /etc/hostname.

### Selecting IPv4 settings for boot

To request a fresh lease at each boot, run the following before install.
On an installed system, mount the target read-write and use config save /dst
after selecting a profile.

    config network dhcp
    config apply
    ifconfig

The selection lives in RAM. The install and config save commands persist it.
The config apply command switches the running interface immediately. It is
optional when preparing another machine. The dhcp command alone does not
select a boot profile. Neither the lease nor its remaining time is saved.
A DHCP acknowledgement replaces the active DNS server. The configured DNS in
/etc/network.conf remains unchanged and is the value saved for later static use. If the server is
unreachable at boot, the shell remains usable with IPv4 unconfigured. Retry
with dhcp. Lease renewal currently requires dhcp renew.

A static example for a QEMU user network follows. Use an available host
address, a prefix of 1 to 30 and a distinct gateway in the same subnet.

    config network static 10.0.2.24/24 10.0.2.2
    config dns 10.0.2.3
    config apply
    ping 10.0.2.2 1
    config save /dst

Use config network default to select the original QEMU address 10.0.2.15/24
and gateway 10.0.2.2. After config reload or config reset the hostname and
DNS take effect in memory. Use config apply to change the running address.

### Settings file and recovery

The generated Limine command line uses log=ram and config=XXXXXXXX (eight
hex digits from the FAT32 volume ID). With no config argument no disk is
scanned for settings. At boot a read-only probe requires a unique matching
registered FAT32 volume. Missing, ambiguous or invalid settings leave the
RAM defaults in place. A VIBRA3 record contains a version, volume ID, six bounded text files and CRC32.
The files are /etc/hostname, /etc/network.conf, /etc/netlog.conf, /etc/sshd.conf,
/etc/fstab and /etc/passwd. Each file is limited to 4096 bytes and the record
to 32768 bytes. Private SSH seeds and public key files are excluded. Legacy
VIBRA1 and VIBRA2 records remain readable. CRC detects corruption and provides
no authentication. Hostname and network text are normalized during saving.
The other four files retain their exact bytes. Restoring configuration never
starts SSH or netlog and never applies fstab. Account metadata is applied after
initializing the existing users. Local authentication remains a demonstration.
Saving refuses invalid or foreign records. Neither a writable mount nor disk logging is enabled by loading it.

Run make install-test with sfdisk, mtools and dosfstools to exercise an
existing FAT32 ESP on a disposable GPT disk in QEMU. The test checks file
contents, fsck.fat, every byte outside the ESP and cold boots with static
addressing, DHCP and a silent LAN. A final boot checks fallback after
deliberately damaging the settings file and verifies the damaged bytes
remain on disk.

To exercise the exact release ISO without COM1, run the script below with
the path produced by make install-iso. QEMU uses a temporary GPT image.

    python3 scripts/qemu-install-noserial-test.py build/vibra-installer.iso

## Whole-disk image workflow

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
