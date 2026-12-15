// fs/disk_manager.rs — реестр блочных устройств и их разделов.
//
// Один физический диск (например, SATA-порт AHCI) может содержать несколько
// разделов. Файловая система монтируется не с диска, а с раздела, поэтому
// менеджер хранит «окна» (offset + размер) поверх общего устройства.
//
// Устройство хранится как `SharedDisk`: так можно выдать
// файловой системе независимое окно, не отбирая диск у менеджера.

use super::disk::{DiskIo, SharedDisk};
use super::partition::PartitionDisk;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::boxed::Box;

/// Запись реестра: диск или раздел.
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
    /// Смещение в байтах (для вывода в `df`/`lsblk`).
    pub fn offset_bytes(&self) -> u64 { self.offset * 512 }

    /// Размер в мебибайтах.
    pub fn size_mb(&self) -> u64 { (self.sectors * 512) / (1024 * 1024) }
}

/// Менеджер дисков для монтирования
pub struct DiskManager {
    disks: Vec<DiskEntry>,
}

impl DiskManager {
    pub fn new() -> Self {
        Self { disks: Vec::new() }
    }

    /// Зарегистрировать устройство с известными параметрами.
    pub fn add_entry(&mut self, entry: DiskEntry) -> usize {
        self.disks.push(entry);
        self.disks.len() - 1
    }

    /// Открыть окно на устройство/раздел по индексу.
    ///
    /// Возвращает `Box<dyn DiskIo>`, который можно передать в `Fat32Fs::new` и
    /// т.п. Для «безымянных» дисков (sectors == 0) границы не проверяются.
    pub fn open(&self, index: usize) -> Option<Box<dyn DiskIo>> {
        let e = self.disks.get(index)?;
        if e.sectors == 0 {
            return Some(Box::new(super::disk::CountingDisk::new(Box::new(
                e.disk.clone(),
            ))));
        }
        Some(Box::new(super::disk::CountingDisk::new(Box::new(
            PartitionDisk::new(e.disk.clone(), e.offset, e.sectors),
        ))))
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
    pub fn remove_by_driver(&mut self, driver: &str) -> usize {
        let before = self.disks.len();
        self.disks.retain(|e| e.driver != driver);
        before - self.disks.len()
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

impl Default for DiskManager {
    fn default() -> Self {
        Self::new()
    }
}
