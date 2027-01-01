// fs/disk_manager.rs — реестр блочных устройств и их разделов.
//
// Один физический диск (например, SATA-порт AHCI) может содержать несколько
// разделов. Файловая система монтируется не с диска, а с раздела, поэтому
// менеджер хранит «окна» (offset + размер) поверх общего устройства.
//
// Устройство хранится как `SharedDisk`: так можно выдать
// файловой системе независимое окно, не отбирая диск у менеджера.

use super::disk::{CountingDisk, DiskIo, Registry, SharedDisk};
use super::vfs::FsError;
use alloc::sync::Arc;
use spin::Mutex;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::boxed::Box;

/// Запись реестра: диск или раздел.
#[derive(Clone)]
pub struct DiskEntry {
    /// Имя вида `sda`, `sda1`, `ram0`.
    pub name: String,
    /// `"disk"` или `"partition"`.
    pub kind: &'static str,
    /// Размер в 512-байтных секторах.
    pub sectors: u64,
    /// Начало окна в секторах родительского устройства.
    pub offset: u64,
    /// Определённый тип ФС: `fat32`, `ntfs`, `ext2`, `gpt`, `mbr`, `unknown`.
    pub fs_type: &'static str,
    /// Драйвер, который нашёл устройство: `ahci`, `ide`, `nvme`, `atapi`,
    /// `usb`, `ram`.
    pub driver: &'static str,
    /// Модель устройства (пусто, если драйвер её не сообщает).
    pub model: String,
    /// Серийный номер (пусто, если недоступен).
    pub serial: String,
    /// Размер логического сектора устройства (512 или 4096).
    pub sector_size: usize,
    /// Метка тома (FAT `LABEL` из BPB) или GPT-имя раздела.
    pub label: String,
    /// Общее устройство ввода-вывода.
    pub disk: SharedDisk,
}

impl DiskEntry {
    pub(crate) fn open(&self, write: bool) -> Result<Box<dyn DiskIo>, FsError> {
        let window = if write {
            self.disk.open_rw(self.offset, self.sectors)?
        } else {
            self.disk.open_ro(self.offset, self.sectors)?
        };
        Ok(Box::new(CountingDisk::new(Box::new(window))))
    }

    /// Смещение в байтах (для вывода в `df`/`lsblk`).
    pub fn offset_bytes(&self) -> u64 { self.offset * 512 }

    /// Размер в мебибайтах.
    pub fn size_mb(&self) -> u64 { (self.sectors * 512) / (1024 * 1024) }
}

/// Last failed probe for one USB attachment, retained without a DiskEntry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UsbProbeFailure {
    pub stage: &'static str,
    pub error: FsError,
}

const USB_PROBE_FAILURE_HISTORY: usize = 64;

/// Менеджер дисков для монтирования
pub struct DiskManager {
    disks: Vec<DiskEntry>,
    usb_connections: Vec<(u64, SharedDisk)>,
    usb_probe_failures: Vec<(u64, UsbProbeFailure)>,
    registry: Registry,
}

impl DiskManager {
    pub fn new() -> Self {
        Self { disks: Vec::new(), usb_connections: Vec::new(), usb_probe_failures: Vec::new(), registry: Arc::new(Mutex::new(Default::default())) }
    }

    /// Staging area for probes, using the live registry's admission table.
    pub(super) fn staging(&self) -> Self {
        Self { disks: Vec::new(), usb_connections: Vec::new(), usb_probe_failures: Vec::new(), registry: self.registry.clone() }
    }

    pub(crate) fn register_disk(&self, slot: u64, sectors: u64, usb: bool, device: Box<dyn DiskIo>) -> Result<SharedDisk, FsError> {
        SharedDisk::register(self.registry.clone(), slot, sectors, usb, device)
    }

    pub(crate) fn add_entry(&mut self, entry: DiskEntry) -> usize {
        self.disks.push(entry);
        self.disks.len() - 1
    }

    pub fn open(&self, index: usize) -> Result<Box<dyn DiskIo>, FsError> {
        self.disks.get(index).ok_or(FsError::NotFound)?.open(false)
    }

    /// Информация для `mount`/`df`: (имя, вид, сектора, тип ФС).
    pub fn info(&self, index: usize) -> Option<(&str, &'static str, u64, &'static str)> {
        let e = self.disks.get(index)?;
        Some((e.name.as_str(), e.kind, e.sectors, e.fs_type))
    }

    /// Все записи (для листинга).
    pub fn entries(&self) -> &[DiskEntry] { &self.disks }

    /// Найти индекс по имени (`sda1`).
    pub fn find_by_name(&self, name: &str) -> Option<usize> {
        self.disks.iter().position(|e| e.name == name)
    }

    /// Удалить записи указанного драйвера. Возвращает число удалённых.
    ///
    /// Нужно для hotplug: при отключении USB-накопителя его записи должны
    /// исчезнуть из `disks`, иначе команда показывает диск, чтение которого
    /// сразу падает с `NoDevice`.
    ///
    /// Точки монтирования, которые уже держат `Arc` на устройство, не
    /// трогаются: размонтировать их должен пользователь (`umount`).
    pub(super) fn remove_disconnected_usb(&mut self, mut connected: impl FnMut(u64) -> bool) -> usize {
        let before = self.disks.len();
        self.usb_connections.retain(|(connection, disk)| {
            if connected(*connection) {
                return true;
            }
            disk.revoke();
            self.disks.retain(|entry| !entry.disk.same_device(disk));
            false
        });
        before - self.disks.len()
    }

    pub(super) fn track_usb(&mut self, connection: u64, disk: &SharedDisk) {
        self.usb_probe_failures.retain(|(id, _)| *id != connection);
        self.usb_connections.push((connection, disk.clone()));
    }

    /// Bounded RAM history survives quarantine and unplug. An absent usable
    /// transport is not proof of physical disconnection. Connection IDs are
    /// never reused, and a successful probe clears its previous failure.
    pub(super) fn record_usb_probe_failure(&mut self, connection: u64, failure: UsbProbeFailure) {
        if let Some(index) = self.usb_probe_failures.iter().position(|(id, _)| *id == connection) {
            self.usb_probe_failures.remove(index);
        } else if self.usb_probe_failures.len() == USB_PROBE_FAILURE_HISTORY {
            self.usb_probe_failures.remove(0);
        }
        self.usb_probe_failures.push((connection, failure));
    }

    pub(crate) fn usb_probe_failure(&self, connection: u64) -> Option<UsbProbeFailure> {
        self.usb_probe_failures.iter().find(|(id, _)| *id == connection).map(|(_, failure)| *failure)
    }

    /// Snapshot under the registry lock, then format after releasing it.
    /// History can include previous attachments and is not a live inventory.
    pub(crate) fn usb_probe_failures(&self) -> &[(u64, UsbProbeFailure)] {
        &self.usb_probe_failures
    }

    pub(super) fn remove_device(&mut self, disk: &SharedDisk) {
        disk.revoke();
        self.disks.retain(|entry| !entry.disk.same_device(disk));
    }

    pub(super) fn has_usb(&self, connection: u64) -> bool {
        self.usb_connections.iter().any(|(id, _)| *id == connection)
    }

    /// Diagnose a physical USB disk, never a partition or recycled slot.
    pub(crate) fn usb_disk_name(&self, connection: u64) -> Option<&str> {
        let (_, disk) = self.usb_connections.iter().find(|(id, _)| *id == connection)?;
        self.disks.iter().find(|entry| entry.kind == "disk" && entry.disk.same_device(disk))
            .map(|entry| entry.name.as_str())
    }

    pub(super) fn append_usb(&mut self, pending: &mut Self) {
        assert!(Arc::ptr_eq(&self.registry, &pending.registry));
        for (connection, failure) in pending.usb_probe_failures.drain(..) {
            self.record_usb_probe_failure(connection, failure);
        }
        for (connection, _) in &pending.usb_connections {
            self.usb_probe_failures.retain(|(id, _)| id != connection);
        }
        self.usb_connections.append(&mut pending.usb_connections);
        self.disks.append(&mut pending.disks);
    }

    pub(super) fn free_sd_name(&self) -> Option<String> {
        (0..26 * 27).map(|index| {
            let letter = (b'a' + (index % 26) as u8) as char;
            if index < 26 {
                alloc::format!("sd{letter}")
            } else {
                let prefix = (b'a' + (index / 26 - 1) as u8) as char;
                alloc::format!("sd{prefix}{letter}")
            }
        }).find(|name| self.find_by_name(name).is_none())
    }


    /// Найти устройство по метке тома (`LABEL=VIBRALOG`).
    pub fn find_by_label(&self, label: &str) -> Option<usize> {
        let mut matches = self.disks
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.label.is_empty() && e.label.eq_ignore_ascii_case(label));
        let (idx, _) = matches.next()?;
        matches.next().is_none().then_some(idx)
    }

    /// Количество дисков
    pub fn count(&self) -> usize {
        self.disks.len()
    }
}

#[cfg(test)]
#[test]
fn sd_names_continue_after_z_without_aliases() {
    let mut mgr = DiskManager::new();
    let disk = mgr.register_disk(0, 128, false, Box::new(crate::memdisk::MemDisk::fat32())).unwrap();
    for i in 0..28 {
        let name = mgr.free_sd_name().unwrap();
        match i {
            25 => assert_eq!(name, "sdz"),
            26 => assert_eq!(name, "sdaa"),
            27 => assert_eq!(name, "sdab"),
            _ => {}
        }
        assert!(mgr.find_by_name(&name).is_none());
        mgr.add_entry(DiskEntry { name, kind: "disk", sectors: 128, offset: 0,
            fs_type: "fat32", driver: "test", model: String::new(), serial: String::new(),
            sector_size: 512, label: String::new(), disk: disk.clone() });
    }
}

impl Default for DiskManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "lease_integration_tests.rs"]
mod lease_integration_tests;
