use super::CmdResult;
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_GREEN, COLOR_RED, COLOR_YELLOW};
use crate::fs;
use crate::fs::FileSystem;
use alloc::boxed::Box;
use alloc::format;

#[path = "mount/args.rs"]
mod args;

/// Разобрать аргумент-идентификатор диска: `sda1` или `2`.
fn parse_disk_id(arg: &str) -> Option<usize> {
    if let Ok(id) = arg.parse::<usize>() {
        return Some(id);
    }
    let mgr = fs::get_disk_manager().lock();
    // `LABEL=VIBRALOG` — поиск по метке тома/раздела.
    if let Some(label) = arg.strip_prefix("LABEL=") {
        return mgr.find_by_label(label);
    }
    mgr.find_by_name(arg)
}

/// Команда mount - список или монтирование файловых систем
pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    if args.is_empty() {
        // Показать список смонтированных ФС
        console.print_colored("Mounted filesystems:\n", COLOR_CYAN);
        console.print_colored("====================\n", COLOR_CYAN);

        let mounts = fs::list_mounts();
        if mounts.is_empty() {
            console.print_colored("  No filesystems mounted\n", COLOR_RED);
        } else {
            for mount in mounts {
                console.print(&format!("  {}\n", mount));
            }
        }

        console.print("\n");
        console.print_colored("Available disk devices:\n", COLOR_YELLOW);
        // Copy only the listing metadata. Framebuffer redraw and the console
        // mirrors must not keep the device registry locked.
        let devices: alloc::vec::Vec<_> = {
            let mgr = fs::get_disk_manager().lock();
            mgr.entries()
                .iter()
                .map(|e| (e.name.clone(), e.kind, e.size_mb(), e.fs_type))
                .collect()
        };
        if devices.is_empty() {
            console.print_colored("  No block devices found\n", COLOR_RED);
        } else {
            console.print("  ID  NAME   TYPE       SIZE       FS\n");
            for (id, (name, kind, size, fs_type)) in devices.iter().enumerate() {
                console.print(&format!(
                    "  {:<3} {:<6} {:<10} {:>6} MB  {}\n",
                    id, name, kind, size, fs_type
                ));
            }
        }

        console.print("\n");
        console.print_colored("Usage:\n", COLOR_CYAN);
        console.print("  mount                                - show mounted filesystems\n");
        console.print("  mount <path> auto <disk_id|name>     - auto-detect (read-only)\n");
        console.print("  mount <path> fat32 <disk_id|name>    - mount FAT32 (read-only)\n");
        console.print("  mount <path> fat32 <disk_id|name> rw - mount FAT32 read/write\n");
        console.print("  mount <path> ext <disk_id|name>      - mount EXT2/3/4 (read-only)\n");
        console.print("  mount <path> ntfs <disk_id|name>     - mount NTFS (read-only)\n");
        console.print("  mount <path> btrfs <disk_id|name>    - mount supported Btrfs volumes (read-only)\n");
        console.print("  mount <path> exfat <disk_id|name>    - mount exFAT (read-only)\n");
        console.print("  mount <path> iso9660 <disk_id|name>  - mount ISO9660 (read-only)\n");
        console.print("  mount <path> ramfs                   - mount RAMFS\n");
        console.print("  mount /dev/sdX1 /mnt [rw]            - Linux-style alias\n");
        console.print("  mount sda1 /mnt/ [rw]                - auto-detect, read-only by default\n");
        console.print("  mount /mnt auto LABEL=VIBRALOG       - by volume label\n");
        console.print("\n");
        console.print_colored(
            "Write access to physical media is opt-in: pass 'rw' explicitly.\n",
            COLOR_YELLOW,
        );
        return CmdResult::Ok;
    }

    let Some(args::MountArgs {
        path,
        fs_type,
        device,
        write,
    }) = args::parse(args)
    else {
        console.print_colored(
            "Usage: mount <path> <type> <device> [rw] | mount /dev/<name> <path> [rw] | mount <path> ramfs\n",
            COLOR_RED,
        );
        return CmdResult::Ok;
    };
    let Some(dev) = device else {
        console.print(&format!("  Mounting RAMFS at {}... ", path));
        let mut ramfs = fs::RamFs::new();
        if ramfs.mount().is_ok() {
            if fs::mount_fs(path, Box::new(ramfs), false).is_ok() {
                console.print_colored("OK\n", COLOR_GREEN);
            } else {
                console.print_colored("FAILED (already mounted)\n", COLOR_RED);
            }
        } else {
            console.print_colored("FAILED\n", COLOR_RED);
        }
        return CmdResult::Ok;
    };

    let Some(disk_id) = parse_disk_id(dev) else {
        console.print_colored(&format!("Unknown disk: {}\n", dev), COLOR_RED);
        return CmdResult::Ok;
    };

    console.print(&format!(
        "  Mounting {} at {} from disk {}... ",
        fs_type, path, dev
    ));

    let detected = {
        let mgr = fs::get_disk_manager().lock();
        mgr.info(disk_id).map(|(_, _, _, t)| t)
    };
    if matches!(detected, Some("gpt") | Some("mbr")) && fs_type == "auto" {
        console.print_colored("SKIPPED (partition table, not a filesystem)\n", COLOR_RED);
        console.print_colored(
            &format!(
                "  Mount a partition instead: mount {} auto {}1\n",
                path, dev
            ),
            COLOR_YELLOW,
        );
        return CmdResult::Ok;
    }
    if matches!(detected, Some("fat12") | Some("fat16")) {
        console.print_colored(
            "SKIPPED (FAT12/FAT16 is not supported; only FAT32)\n",
            COLOR_RED,
        );
        return CmdResult::Ok;
    }
    if write && !matches!(fs_type, "auto" | "fat32" | "vfat") {
        console.print_colored("FAILED: only FAT32 supports rw\n", COLOR_RED);
        return CmdResult::Ok;
    }
    // Guard должен быть отпущен до чтения суперблока драйвером.
    let open_disk = || fs::get_disk_manager().lock().open(disk_id);

    let result = match fs_type {
        "auto" => {
            if write {
                fs::mount_auto_rw(path, disk_id).map(|s| format!("OK ({}, rw)", s))
            } else {
                fs::mount_auto(path, disk_id).map(|s| format!("OK ({}, ro)", s))
            }
        }
        "fat32" | "vfat" => match open_disk() {
            Some(disk) if write => {
                fs::mount_fat32_rw(path, disk).map(|_| format!("OK (fat32, rw)"))
            }
            Some(disk) => fs::mount_fat32(path, disk).map(|_| format!("OK (fat32, ro)")),
            None => Err(fs::FsError::NotFound),
        },
        "ext" | "ext2" | "ext3" | "ext4" => match open_disk() {
            Some(disk) => fs::mount_ext(path, disk, true).map(|name| format!("OK ({}, ro)", name)),
            None => Err(fs::FsError::NotFound),
        },
        "ntfs" => match open_disk() {
            Some(disk) => fs::mount_ntfs(path, disk).map(|_| format!("OK (ntfs, ro)")),
            None => Err(fs::FsError::NotFound),
        },
        "iso9660" => match open_disk() {
            Some(disk) => fs::mount_iso(path, disk).map(|_| format!("OK (iso9660, ro)")),
            None => Err(fs::FsError::NotFound),
        },
        "btrfs" => match open_disk() {
            Some(disk) => fs::mount_btrfs(path, disk).map(|_| format!("OK (btrfs, ro)")),
            None => Err(fs::FsError::NotFound),
        },
        "exfat" => match open_disk() {
            Some(disk) => fs::mount_exfat(path, disk).map(|_| format!("OK (exfat, ro)")),
            None => Err(fs::FsError::NotFound),
        },
        _ => {
            console.print_colored(&format!("unknown type '{}'\n", fs_type), COLOR_RED);
            return CmdResult::Ok;
        }
    };

    match result {
        Ok(msg) => console.print_colored(&format!("{}\n", msg), COLOR_GREEN),
        Err(e) => console.print_colored(&format!("FAILED: {}\n", e), COLOR_RED),
    }
    CmdResult::Ok
}
