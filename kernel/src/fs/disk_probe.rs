//! Probe partition metadata without depending on a hardware transport.
use super::disk::{DiskIo, SharedDisk};
use super::disk_manager::{DiskEntry, DiskManager, UsbProbeFailure};
use super::partition::{detect_fs_type, part_name, read_partitions};

/// Publish one live USB attachment or retain its failure without unsafe windows.
pub(super) fn publish_usb(
    mgr: &mut DiskManager,
    name: &str,
    connection: u64,
    shared: SharedDisk,
    sectors: u64,
    meta: DiskMeta<'_>,
    is_live: impl FnOnce() -> bool,
) -> usize {
    let result = register_checked(mgr, name, shared.clone(), sectors, meta);
    match result {
        Ok(added) if is_live() => {
            mgr.track_usb(connection, &shared);
            added
        }
        outcome => {
            let failure = outcome.err().unwrap_or(UsbProbeFailure {
                stage: "attachment after probe", error: super::vfs::FsError::IoError,
            });
            crate::println!("[BLK] {name}: USB {} failed ({:?})", failure.stage, failure.error);
            mgr.record_usb_probe_failure(connection, failure);
            mgr.remove_device(&shared);
            0
        }
    }
}

/// Регистрирует диск и его разделы. Возвращает число добавленных записей.
/// Метка тома из BPB FAT (смещение 0x47, 11 байт, добита пробелами).
///
/// Читается только если сектор похож на FAT: иначе для NTFS/ISO вернётся
/// пустая строка, и в `disks` не появится мусор.
fn fat_label(disk: &mut dyn DiskIo) -> alloc::string::String {
    let mut s = [0u8; 512];
    if disk.read(0, &mut s).is_err() { return alloc::string::String::new(); }
    if s[510] != 0x55 || s[511] != 0xAA {
        return alloc::string::String::new();
    }
    let bps = u16::from_le_bytes([s[11], s[12]]);
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return alloc::string::String::new();
    }
    let raw = &s[71..82];
    let text = core::str::from_utf8(raw).unwrap_or("").trim();
    alloc::string::String::from(text)
}

/// Метка тома для известного типа ФС.
///
/// FAT хранит её в BPB (смещение 0x47), exFAT — записью 0x83 в корневом
/// каталоге, у остальных ФС метки нет.
fn fs_label(disk: &mut dyn DiskIo, fs: &str) -> alloc::string::String {
    match fs {
        "fat12" | "fat16" | "fat32" => fat_label(disk),
        "exfat" => super::exfat::volume_label(disk).unwrap_or_default(),
        "iso9660" => super::iso9660::volume_label(disk).unwrap_or_default(),
        _ => alloc::string::String::new(),
    }
}

pub(super) struct DiskMeta<'a> {
    pub(super) driver: &'static str,
    pub(super) model: &'a str,
    pub(super) serial: &'a str,
    pub(super) sector_size: usize,
}

pub(super) fn register(
    mgr: &mut DiskManager,
    disk_name: &str,
    shared: SharedDisk,
    sectors: u64,
    meta: DiskMeta<'_>,
) -> usize {
    match register_checked(mgr, disk_name, shared, sectors, meta) {
        Ok(added) => added,
        Err(failure) => {
            crate::println!("[BLK] {disk_name}: {} failed ({:?})", failure.stage, failure.error);
            0
        }
    }
}

fn register_checked(
    mgr: &mut DiskManager,
    disk_name: &str,
    shared: SharedDisk,
    sectors: u64,
    meta: DiskMeta<'_>,
) -> Result<usize, UsbProbeFailure> {
    let mut added = 0usize;

    if sectors == 0 || sectors > u64::MAX / 512 {
        return Err(UsbProbeFailure { stage: "capacity", error: super::vfs::FsError::InvalidPath });
    }
    let mut view = shared.open_ro(0, sectors)
        .map_err(|error| UsbProbeFailure { stage: "read-only probe window", error })?;
    // Hybrid installer CDs carry a 512-byte GPT for USB boot. On a
    // read-only ATAPI CD the 2048-byte ISO volume is the whole medium.
    // Never create partition windows from that alternate geometry.
    let optical_iso = meta.driver == "atapi" && shared.is_read_only()
        && meta.sector_size == 2048 && detect_fs_type(&mut view) == "iso9660";
    let partitions = if optical_iso { Ok(alloc::vec::Vec::new()) }
        else { read_partitions(&mut view, sectors) };
    let parts = partitions.map_err(|error| UsbProbeFailure { stage: "partition table", error })?;

    // Тип ФС самого диска (актуально для «superfloppy» без таблицы).
    let (disk_fs, disk_label) = {
        let fs = detect_fs_type(&mut view);
        // A valid table owns sector zero even if a crafted BPB there also
        // passes filesystem detection. Never expose such a disk as FAT RW.
        let fs = if !parts.is_empty() && !matches!(fs, "mbr" | "gpt" | "iso9660") { "partitioned" } else { fs };
        let label = fs_label(&mut view, fs);
        (fs, label)
    };

    mgr.add_entry(DiskEntry {
        name: alloc::string::String::from(disk_name),
        kind: "disk",
        sectors,
        offset: 0,
        fs_type: disk_fs,
        driver: meta.driver,
        model: alloc::string::String::from(meta.model),
        serial: alloc::string::String::from(meta.serial),
        sector_size: meta.sector_size.max(512),
        label: disk_label,
        disk: shared.clone(),
    });
    added += 1;

    for p in parts {
        let name = part_name(disk_name, p.index);
        let (fs_type, win_label) = {
            // detect_fs_type читает сектор 0 окна, поэтому нужен сдвиг —
            // делаем отдельное окно через PartitionDisk.
            let Ok(mut win) = shared.open_ro(p.start_lba, p.sectors) else { continue };
            let fs = detect_fs_type(&mut win);
            let label = fs_label(&mut win, fs);
            (fs, label)
        };
        // GPT-имя приоритетнее метки FAT: пользователь задаёт его при
        // разметке, и оно не зависит от ФС внутри.
        let label = if !p.label.is_empty() { p.label.clone() } else { win_label };

        crate::println!(
            "[BLK] {}: {} МиБ, тип {}, ФС {}",
            name,
            (p.sectors * 512) / (1024 * 1024),
            p.kind.as_str(),
            fs_type
        );

        mgr.add_entry(DiskEntry {
            name,
            kind: "partition",
            sectors: p.sectors,
            offset: p.start_lba,
            fs_type,
            driver: meta.driver,
            model: alloc::string::String::from(meta.model),
            serial: alloc::string::String::from(meta.serial),
            sector_size: meta.sector_size.max(512),
            label,
            disk: shared.clone(),
        });
        added += 1;
    }

    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::vfs::FsError;
    use alloc::boxed::Box;
    use crate::memdisk::MemDisk;

    fn metadata() -> DiskMeta<'static> {
        DiskMeta { driver: "usb", model: "host test", serial: "", sector_size: 512 }
    }

    fn invalid_partition_disk() -> MemDisk {
        let media = MemDisk::fat32();
        {
            let mut state = media.0.lock().unwrap();
            state.image.fill(0);
            state.image[510..512].copy_from_slice(&[0x55, 0xaa]);
            state.image[450] = 0x0c;
            state.image[454..458].copy_from_slice(&120u32.to_le_bytes());
            state.image[458..462].copy_from_slice(&20u32.to_le_bytes());
        }
        media
    }

    #[test]
    fn failed_usb_partition_probe_retains_initial_and_staged_causes_without_entries() {
        let mut manager = DiskManager::new();
        for staged in [false, true] {
            let media = invalid_partition_disk();
            let connection = if staged { 43 } else { 42 };
            let shared = manager.register_disk(0x1000 + connection, 128, true, Box::new(media.clone())).unwrap();
            let mut pending = manager.staging();
            let destination = if staged { &mut pending } else { &mut manager };
            assert_eq!(publish_usb(destination, "sdb", connection, shared, 128, metadata(), || panic!("failed partition probe cannot publish")), 0);
            if staged { manager.append_usb(&mut pending); }
            assert_eq!(manager.usb_probe_failure(connection), Some(UsbProbeFailure { stage: "partition table", error: FsError::InvalidPath }));
            assert_eq!(manager.count(), 0);
            assert!(!manager.has_usb(connection));
            let state = media.0.lock().unwrap();
            assert!(state.reads > 0);
            assert_eq!((state.writes, state.flushes), (0, 0));
        }
        manager.remove_disconnected_usb(|_| false);
        assert_eq!(manager.usb_probe_failures().len(), 2);
    }

    #[test]
    fn usb_probe_distinguishes_io_failure_and_revokes_late_quarantine() {
        let mut manager = DiskManager::new();
        let media = MemDisk::fat32();
        media.0.lock().unwrap().fail_read = Some(0);
        let shared = manager.register_disk(1, 128, true, Box::new(media.clone())).unwrap();
        assert_eq!(publish_usb(&mut manager, "sdb", 42, shared, 128, metadata(), || true), 0);
        assert_eq!(manager.usb_probe_failure(42), Some(UsbProbeFailure { stage: "partition table", error: FsError::IoError }));

        let media = MemDisk::fat32();
        let shared = manager.register_disk(2, 128, true, Box::new(media.clone())).unwrap();
        assert_eq!(publish_usb(&mut manager, "sdb", 43, shared, 128, metadata(), || false), 0);
        assert_eq!(manager.usb_probe_failure(43), Some(UsbProbeFailure { stage: "attachment after probe", error: FsError::IoError }));
        assert_eq!(manager.count(), 0);
        assert!(!manager.has_usb(43));
        let state = media.0.lock().unwrap();
        assert_eq!((state.writes, state.flushes), (0, 0));
    }
}
