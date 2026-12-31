// fs/blockdev.rs — обнаружение блочных устройств и их разделов.
//
// Связывает драйверы (AHCI, IDE/PATA, NVMe, ATAPI, USB mass storage) с VFS:
// создаёт по одному диску на найденное устройство, читает таблицу разделов
// (MBR/GPT) и регистрирует в DiskManager как `sda`, `sda1`, `sdb`, ...
//
// Порядок имён: сначала SATA (`sda`...), затем USB продолжает буквы. На
// ThinkPad T450 внутренний SSD — sda, загрузочная флешка — sdb.

use super::disk::{DiskIo, SharedDisk};
use super::disk_manager::{DiskEntry, DiskManager};
use super::partition::{detect_fs_type, part_name, read_partitions};
use alloc::boxed::Box;

/// Only blockdev can hand a physical transport to the live registry (or its
/// staging view). Driver metadata does not grant this authority.
pub(crate) struct TransportRegistration<'a>(&'a DiskManager);

impl TransportRegistration<'_> {
    pub(crate) fn register(
        &self, slot: u64, sectors: u64, usb: bool, transport: Box<dyn DiskIo>,
    ) -> Result<SharedDisk, super::vfs::FsError> {
        self.0.register_disk(slot, sectors, usb, transport)
    }
}

/// Обнаружить блочные устройства и их разделы.
///
/// Возвращает количество добавленных записей (диски + разделы).
pub(super) fn probe(mgr: &mut DiskManager) -> usize {
    probe_ahci(mgr) + probe_ide(mgr) + probe_nvme(mgr) + probe_atapi(mgr) + probe_usb(mgr)
}

/// IDE/PATA-диски (BIOS держит SATA в legacy-режиме).
///
/// Драйвер `drivers/ide` опрашивает порты 0x1F0/0x170 и умеет только
/// читать. Раньше он был подключён лишь как приёмник boot-лога: `probe()`
/// его не вызывал, поэтому на машине с IDE-режимом `disks`/`mount` диск не
/// видели вообще.
fn probe_ide(mgr: &mut DiskManager) -> usize {
    let infos = crate::drivers::ide::disks();
    let mut added = 0usize;

    for (offset, info) in infos.iter().enumerate() {
        let Some(disk) = crate::drivers::ide::open(offset) else {
            continue;
        };
        if info.sectors == 0 {
            continue;
        }

        let Some(disk_name) = mgr.free_sd_name() else { break };
        crate::println!(
            "[BLK] {}: {} секторов ({} МиБ) [IDE {}]",
            disk_name,
            info.sectors,
            (info.sectors * 512) / (1024 * 1024),
            info.model
        );

        let Ok(shared) = mgr.register_disk(0x100 + offset as u64, info.sectors, false, disk) else { continue };
        added += register(
            mgr,
            &disk_name,
            shared,
            info.sectors,
            DiskMeta {
                driver: "ide",
                model: info.model.as_str(),
                serial: info.serial.as_str(),
                sector_size: 512,
            },
        );
    }

    added
}

/// ATAPI CD/DVD: `sr0`, `sr1`, ... (логические блоки 2048 байт).
fn probe_atapi(mgr: &mut DiskManager) -> usize {
    let ports = crate::drivers::ahci::atapi_ports();
    let mut added = 0usize;

    for (index, port) in ports.iter().enumerate() {
        let Some(disk) = crate::drivers::ahci::AtapiDisk::new(*port) else {
            continue;
        };
        let sectors = disk.sectors_512();
        if sectors == 0 {
            continue;
        }

        let name = alloc::format!("sr{}", index);
        crate::println!(
            "[BLK] {}: {} МиБ [ATAPI CD, {} B/block]",
            name,
            (sectors * 512) / (1024 * 1024),
            disk.sector_size()
        );

        let ss = disk.sector_size();
        let Ok(shared) = mgr.register_disk(u64::from(*port), sectors, false, Box::new(disk)) else { continue };
        added += register(
            mgr,
            &name,
            shared,
            sectors,
            DiskMeta {
                driver: "atapi",
                model: "",
                serial: "",
                sector_size: ss,
            },
        );
    }

    added
}

fn probe_ahci(mgr: &mut DiskManager) -> usize {
    let ports = crate::drivers::ahci::active_ports();
    let mut added = 0usize;

    for port in &ports {
        let Some(info) = crate::drivers::ahci::cached_disk_info(*port) else {
            continue;
        };
        let Some(disk_name) = mgr.free_sd_name() else { break };
        let sectors = info.total_sectors;
        let model = info.model.as_str();

        crate::println!(
            "[BLK] {}: {} секторов ({} МиБ){}",
            disk_name,
            sectors,
            (sectors * 512) / (1024 * 1024),
            if model.is_empty() {
                alloc::string::String::new()
            } else {
                alloc::format!(" [{}]", model)
            }
        );

        let Ok(shared) = crate::drivers::ahci::register_disk(&TransportRegistration(mgr), &info) else { continue };

        added += register(
            mgr,
            &disk_name,
            shared,
            sectors,
            DiskMeta {
                driver: "ahci",
                model,
                serial: &info.serial,
                sector_size: info.sector_size as usize,
            },
        );
    }

    added
}

/// NVMe-накопитель: один namespace, 512-байтные сектора для FS.
fn probe_nvme(mgr: &mut DiskManager) -> usize {
    let Some((blocks, block_size)) = crate::drivers::nvme::disk_info() else {
        return 0;
    };
    if blocks == 0 || block_size == 0 {
        return 0;
    }

    // FS/partition layer считает сектора 512-байтными; адаптер в NvmeDisk
    // переводит их в логические блоки устройства (в т.ч. 4Kn).
    let Some(bytes) = blocks.checked_mul(block_size as u64) else {
        crate::println!("[BLK] NVMe capacity cannot be represented in bytes");
        return 0;
    };
    let sectors = bytes / 512;
    if sectors == 0 {
        return 0;
    }

    let Some(disk_name) = mgr.free_sd_name() else { return 0 };
    crate::println!(
        "[BLK] {}: {} секторов ({} МиБ) [NVMe, {} B/block]",
        disk_name,
        sectors,
        (sectors * 512) / (1024 * 1024),
        block_size
    );

    let (model, serial) = crate::drivers::nvme::metadata()
        .unwrap_or_else(|| (alloc::string::String::new(), alloc::string::String::new()));
    let Ok(shared) = crate::drivers::nvme::register_disk(&TransportRegistration(mgr), sectors) else { return 0 };
    register(
            mgr,
            &disk_name,
            shared,
            sectors,
            DiskMeta {
            driver: "nvme",
            model: model.as_str(),
            serial: serial.as_str(),
            sector_size: block_size as usize,
        },
    )
}

/// USB-накопители (mass storage). Нумерация продолжает SATA.
fn probe_usb(mgr: &mut DiskManager) -> usize {
    let infos = crate::drivers::usb::storage::disks();
    let mut added = 0usize;

    for info in &infos {
        if mgr.has_usb(info.connection) || info.sectors == 0 {
            continue;
        }
        let Some(disk_name) = mgr.free_sd_name() else { break };

        added += register_usb(mgr, &disk_name, info);
    }

    added
}

fn register_usb(mgr: &mut DiskManager, name: &str, info: &crate::drivers::usb::storage::DiskInfo) -> usize {
    crate::println!("[BLK] {}: {} секторов ({} МиБ) [USB {}]", name, info.sectors, info.size_mb(), info.model());
    let shared = match info.register_disk(&TransportRegistration(mgr)) {
        Ok(disk) => disk,
        Err(error) => {
            crate::println!("[BLK] {name}: USB registration refused ({error:?})");
            return 0;
        }
    };
    let added = register(mgr, name, shared.clone(), info.sectors, DiskMeta {
        driver: "usb",
        model: &info.model(),
        serial: "",
        sector_size: 512,
    });
    if added != 0 && info.is_live() {
        mgr.track_usb(info.connection, &shared);
        added
    } else {
        mgr.remove_device(&shared);
        0
    }
}

/// Пересобрать записи USB-накопителей после hotplug.
///
/// Удаляет записи отключённых устройств и регистрирует новые.
/// Имена и окна остальных дисков сохраняются. Возвращает `(удалено, добавлено)`.
pub fn refresh_usb() -> Option<(usize, usize)> {
    let manager = super::get_disk_manager();
    // Hotplug runs on the BSP. Keep the registry unlocked for SCSI and
    // partition I/O, and defer if a caller already holds it.
    use core::sync::atomic::{AtomicBool, Ordering};
    static REFRESH: AtomicBool = AtomicBool::new(false);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) { REFRESH.store(false, Ordering::Release); }
    }
    REFRESH.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok()?;
    let _permit = Permit;
    let mut pending = manager.try_lock()?.staging();
    // Сначала синхронизируем список накопителей драйвера: иначе открытие
    // пойдёт по слоту, которого уже нет, и ФС определится как unknown.
    crate::drivers::usb::storage::refresh()?;
    let devices = crate::drivers::usb::storage::disks();
    let removed = manager.lock().remove_disconnected_usb(|id| devices.iter().any(|d| d.connection == id));
    let mut added = 0;
    for info in &devices {
        let name = {
            let mgr = manager.lock();
            if mgr.has_usb(info.connection) || info.sectors == 0 {
                continue;
            }
            mgr.free_sd_name()
        };
        let Some(name) = name else { break };
        added += register_usb(&mut pending, &name, info);
        manager.lock().append_usb(&mut pending);
    }
    Some((removed, added))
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

struct DiskMeta<'a> {
    driver: &'static str,
    model: &'a str,
    serial: &'a str,
    sector_size: usize,
}

fn register(
    mgr: &mut DiskManager,
    disk_name: &str,
    shared: SharedDisk,
    sectors: u64,
    meta: DiskMeta<'_>,
) -> usize {
    let mut added = 0usize;

    if sectors == 0 || sectors > u64::MAX / 512 {
        crate::println!("[BLK] {disk_name}: invalid disk capacity");
        return 0;
    }
    let Ok(mut view) = shared.open_ro(0, sectors) else { return 0; };
    // Hybrid installer CDs carry a 512-byte GPT for USB boot. On a
    // read-only ATAPI CD the 2048-byte ISO volume is the whole medium.
    // Never create partition windows from that alternate geometry.
    let optical_iso = meta.driver == "atapi" && shared.is_read_only()
        && meta.sector_size == 2048 && detect_fs_type(&mut view) == "iso9660";
    let partitions = if optical_iso { Ok(alloc::vec::Vec::new()) }
        else { read_partitions(&mut view, sectors) };
    let parts = match partitions {
        Ok(parts) => parts,
        Err(error) => {
            crate::println!("[BLK] {disk_name}: cannot register invalid/unreadable partitions ({error:?})");
            return 0;
        }
    };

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

    added
}
