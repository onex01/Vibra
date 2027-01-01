// fs/blockdev.rs — обнаружение блочных устройств и их разделов.
//
// Связывает драйверы (AHCI, IDE/PATA, NVMe, ATAPI, USB mass storage) с VFS:
// создаёт по одному диску на найденное устройство, читает таблицу разделов
// (MBR/GPT) и регистрирует в DiskManager как `sda`, `sda1`, `sdb`, ...
//
// Порядок имён: сначала SATA (`sda`...), затем USB продолжает буквы. На
// ThinkPad T450 внутренний SSD — sda, загрузочная флешка — sdb.

use super::disk::{DiskIo, SharedDisk};
use super::disk_manager::{DiskManager, UsbProbeFailure};
use super::disk_probe::{register, publish_usb, DiskMeta};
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
        if mgr.has_usb(info.connection) {
            continue;
        }
        let Some(disk_name) = mgr.free_sd_name() else { break };

        added += register_usb(mgr, &disk_name, info);
    }

    added
}

fn register_usb(mgr: &mut DiskManager, name: &str, info: &crate::drivers::usb::storage::DiskInfo) -> usize {
    if info.sectors == 0 || info.sectors > u64::MAX / 512 {
        let failure = UsbProbeFailure { stage: "capacity", error: super::vfs::FsError::InvalidPath };
        mgr.record_usb_probe_failure(info.connection, failure);
        crate::println!("[BLK] {name}: USB capacity failed ({:?})", failure.error);
        return 0;
    }
    crate::println!("[BLK] {}: {} секторов ({} МиБ) [USB {}]", name, info.sectors, info.size_mb(), info.model());
    let shared = match info.register_disk(&TransportRegistration(mgr)) {
        Ok(disk) => disk,
        Err(error) => {
            crate::println!("[BLK] {name}: USB registration refused ({error:?})");
            mgr.record_usb_probe_failure(info.connection, UsbProbeFailure { stage: "transport registration", error });
            return 0;
        }
    };
    publish_usb(mgr, name, info.connection, shared, info.sectors, DiskMeta {
        driver: "usb",
        model: &info.model(),
        serial: "",
        sector_size: 512,
    }, || info.is_live())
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
            if mgr.has_usb(info.connection) {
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
