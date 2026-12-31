// FAT32 File System Driver — чтение и запись FAT32.
//
// Раскладка тома:
//   [reserved][FAT#1..FAT#n][data clusters...]
// Корневой каталог — обычная цепочка кластеров (`root_cluster`).
//
// Все низкоуровневые операции (сектор, запись элемента активной/зеркальной FAT,
// аллокация/освобождение кластеров, запись по смещению с продлением цепочки)
// реализованы свободными функциями над `Fat32Geo`: один и тот же код
// используют и VFS-обёртка `Fat32Fs`, и `Fat32File`, и приёмник boot-лога.
//
// Запись по умолчанию выключена (`new`), включается `new_rw`: монтирование
// загрузочной флешки не должно её менять без явного согласия.

use super::disk::DiskIo;
use super::vfs::*;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use super::slot::IoSlot;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};


const SECTOR_SIZE: usize = 512;
const FAT_EOC: u32 = 0x0FFF_FFFF;
const FAT_FREE: u32 = 0x0000_0000;
const FAT_MASK: u32 = 0x0FFF_FFFF;
pub(crate) const LOG_VOLUME_LABEL: [u8; 11] = *b"VIBRALOG   ";

/// FAT32 Boot Sector (BPB).
///
/// Первые 11 байт — `jmp_boot[3]` + `oem_name[8]`; без них все поля BPB
/// читались со сдвигом на 11 байт, `bytes_per_sector` оказывался мусором и
/// монтирование любого FAT32 падало с InvalidPath.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Fat32BootSector {
    _jump: [u8; 3],
    _oem: [u8; 8],
    bytes_per_sector: u16,
    sectors_per_cluster: u8,
    reserved_sectors: u16,
    fat_count: u8,
    root_entry_count: u16,
    total_sectors_16: u16,
    media_type: u8,
    fat_size_16: u16,
    sectors_per_track: u16,
    head_count: u16,
    hidden_sectors: u32,
    total_sectors_32: u32,
    fat_size_32: u32,
    ext_flags: u16,
    fs_version: u16,
    root_cluster: u32,
    fs_info_sector: u16,
    backup_boot_sector: u16,
    /// FAT32: 12 зарезервированных байт (0x34..0x3F). Без них `drive_number`
    /// и `volume_label` читались со сдвигом на 12 байт, и метка тома была
    /// нулевой — поиск раздела VIBRALOG не работал.
    _reserved: [u8; 12],
    drive_number: u8,
    _reserved1: u8,
    /// 0x29 = extended boot signature (volume id/label присутствуют).
    _boot_signature: u8,
    _volume_id: u32,
    volume_label: [u8; 11],
    fs_type: [u8; 8],
}

/// FAT32 Directory Entry (32 bytes)
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct FatDirEntry {
    name: [u8; 11],
    attributes: u8,
    reserved: u8,
    creation_time_tenths: u8,
    creation_time: u16,
    creation_date: u16,
    last_access_date: u16,
    first_cluster_high: u16,
    write_time: u16,
    write_date: u16,
    first_cluster_low: u16,
    file_size: u32,
}

impl FatDirEntry {
    const ATTR_DIRECTORY: u8 = 0x10;
    const ATTR_VOLUME_ID: u8 = 0x08;
    const ATTR_LONG_NAME: u8 = 0x0F;

    fn is_directory(&self) -> bool {
        (self.attributes & Self::ATTR_DIRECTORY) != 0
    }
    fn is_file(&self) -> bool {
        !self.is_directory() && (self.attributes & Self::ATTR_VOLUME_ID) == 0
    }
    fn is_long_name(&self) -> bool {
        (self.attributes & Self::ATTR_LONG_NAME) == Self::ATTR_LONG_NAME
    }
    fn is_free(&self) -> bool {
        self.name[0] == 0x00 || self.name[0] == 0xE5
    }
    fn is_end(&self) -> bool {
        self.name[0] == 0x00
    }
    fn get_cluster(&self) -> u32 {
        ((self.first_cluster_high as u32) << 16) | (self.first_cluster_low as u32)
    }
    fn set_cluster(&mut self, cluster: u32) {
        self.first_cluster_high = (cluster >> 16) as u16;
        self.first_cluster_low = (cluster & 0xFFFF) as u16;
    }
    fn append_name(&self, name: &mut String) {
        for &c in &self.name[0..8] {
            if c != b' ' {
                name.push(c as char);
            }
        }
        let ext_start = name.len();
        for &c in &self.name[8..11] {
            if c != b' ' {
                if name.len() == ext_start {
                    name.push('.');
                }
                name.push(c as char);
            }
        }
    }
}

/// Геометрия тома: всё, что нужно для адресации секторов и кластеров.
#[derive(Clone, Copy)]
pub struct Fat32Geo {
    pub fat_start_sector: u64,
    pub fat_write_count: u8,
    pub fat_size: u32,
    pub data_start_sector: u64,
    pub sectors_per_cluster: u8,
    pub cluster_size: u32,
    pub root_cluster: u32,
    pub fs_info_sector: u16,
    /// Полное число кластеров данных (кластеры 2..2+total_clusters).
    pub total_clusters: u32,
    pub volume_label: [u8; 11],
}

impl Fat32Geo {
    pub fn cluster_to_sector(&self, cluster: u32) -> Option<u64> {
        if cluster < 2 || cluster - 2 >= self.total_clusters {
            return None;
        }
        Some(self.data_start_sector + ((cluster - 2) as u64) * self.sectors_per_cluster as u64)
    }
}

fn read_sector(disk: &IoSlot<Box<dyn DiskIo>>, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
    disk.with(|d| d.read(sector, buf))
}

fn write_sector(disk: &IoSlot<Box<dyn DiskIo>>, sector: u64, buf: &[u8]) -> Result<(), FsError> {
    disk.with(|d| d.write(sector, buf))
}

fn barrier(disk: &IoSlot<Box<dyn DiskIo>>) -> Result<(), FsError> {
    disk.with(|d| d.flush())
}

// ==========================================
// FAT: чтение/запись элементов
// ==========================================

fn fat_get(disk: &IoSlot<Box<dyn DiskIo>>, geo: &Fat32Geo, cluster: u32) -> Result<u32, FsError> {
    FatReader::new(disk, geo).get(cluster)
}

struct FatReader<'a> {
    disk: &'a IoSlot<Box<dyn DiskIo>>,
    geo: &'a Fat32Geo,
    cached: Option<u64>,
    buf: [u8; SECTOR_SIZE],
    check_mirrors: bool,
}

impl<'a> FatReader<'a> {
    fn new(disk: &'a IoSlot<Box<dyn DiskIo>>, geo: &'a Fat32Geo) -> Self {
        Self { disk, geo, cached: None, buf: [0; SECTOR_SIZE], check_mirrors: false }
    }

    fn get(&mut self, cluster: u32) -> Result<u32, FsError> {
        self.geo.cluster_to_sector(cluster).ok_or(FsError::IoError)?;
        let offset = u64::from(cluster) * 4;
        let sector = self.geo.fat_start_sector + offset / SECTOR_SIZE as u64;
        let entry = (offset % SECTOR_SIZE as u64) as usize;
        if self.cached != Some(sector) {
            self.cached = None;
            read_sector(self.disk, sector, &mut self.buf)?;
            if self.check_mirrors {
                for copy in 1..u64::from(self.geo.fat_write_count) {
                    let mut mirror = [0; SECTOR_SIZE];
                    read_sector(self.disk, sector + copy * u64::from(self.geo.fat_size), &mut mirror)?;
                    // Reserved top bits may differ, but no link may disagree.
                    if self.buf.chunks_exact(4).zip(mirror.chunks_exact(4)).any(|(a, b)| {
                        a[..3] != b[..3] || (a[3] ^ b[3]) & 0x0f != 0
                    }) {
                        return Err(FsError::IoError);
                    }
                }
            }
            self.cached = Some(sector);
        }
        Ok(u32::from_le_bytes(self.buf[entry..entry + 4].try_into().unwrap()) & FAT_MASK)
    }
}

/// Updates the active FAT or every copy on a mirrored volume.
fn fat_set(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    uncertain: &AtomicBool,
    cluster: u32,
    value: u32,
) -> Result<(), FsError> {
    fat_set_before_write(disk, geo, uncertain, cluster, value, || Ok(()))
}

fn fat_set_before_write(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    uncertain: &AtomicBool,
    cluster: u32,
    value: u32,
    before_write: impl FnOnce() -> Result<(), FsError>,
) -> Result<(), FsError> {
    if uncertain.load(Ordering::Acquire) { return Err(FsError::IoError); }
    let offset = cluster as u64 * 4;
    let sector_in_fat = offset / SECTOR_SIZE as u64;
    let entry = (offset % SECTOR_SIZE as u64) as usize;

    // Read/verify all copies before changing any of them. A failed write can
    // leave only some copies updated; retire this writer in that case.
    let mut buffers = [[0; SECTOR_SIZE]; 4];
    let mut expected = None;
    for (copy, buf) in buffers[..geo.fat_write_count as usize].iter_mut().enumerate() {
        let sector = geo.fat_start_sector + copy as u64 * u64::from(geo.fat_size) + sector_in_fat;
        read_sector(disk, sector, buf)?;
        let old = u32::from_le_bytes(buf[entry..entry + 4].try_into().unwrap());
        if expected.replace(old & FAT_MASK).is_some_and(|v| v != old & FAT_MASK) {
            uncertain.store(true, Ordering::Release);
            return Err(FsError::IoError);
        }
        // Preserve neighboring entries and the reserved bits of this copy.
        let updated = (old & !FAT_MASK) | (value & FAT_MASK);
        buf[entry..entry + 4].copy_from_slice(&updated.to_le_bytes());
    }
    before_write()?;
    for (copy, buf) in buffers[..geo.fat_write_count as usize].iter().enumerate() {
        let sector = geo.fat_start_sector + copy as u64 * u64::from(geo.fat_size) + sector_in_fat;
        if let Err(error) = write_sector(disk, sector, buf) {
            uncertain.store(true, Ordering::Release);
            return Err(error);
        }
    }
    Ok(())
}

fn is_end_of_chain(value: u32) -> bool {
    value >= 0x0FFF_FFF8
}

impl FatReader<'_> {
    fn walk(&mut self, start: u32, cancel: bool, mut visit: impl FnMut(u32) -> Result<(), FsError>) -> Result<u32, FsError> {
        if start == 0 {
            return Ok(0);
        }

        let mut cluster = start;
        // Brent's cycle detection uses the same forward reads as traversal.
        let mut checkpoint = start;
        let mut span = 1;
        let mut since_checkpoint = 0;
        for i in 0..self.geo.total_clusters {
            if cancel && i % 128 == 0 && crate::poll_cancel() { return Err(FsError::Cancelled); }
            let next = self.get(cluster)?;
            visit(cluster)?;
            if is_end_of_chain(next) {
                return Ok(i + 1);
            }
            since_checkpoint += 1;
            if next == checkpoint { return Err(FsError::IoError); }
            if since_checkpoint == span {
                checkpoint = next;
                span *= 2;
                since_checkpoint = 0;
            }
            cluster = next;
        }
        Err(FsError::IoError)
    }
}

/// Освобождает всю цепочку начиная с `start`.
fn free_chain(disk: &IoSlot<Box<dyn DiskIo>>, geo: &Fat32Geo, uncertain: &AtomicBool, start: u32) -> Result<(), FsError> {
    if start != 0 && uncertain.load(Ordering::Acquire) { return Err(FsError::IoError); }
    // Complete validation before the first FAT update.
    let mut fat = FatReader::new(disk, geo);
    fat.check_mirrors = true;
    let len = fat.walk(start, false, |_| Ok(()))?;
    let mut cluster = start;
    for _ in 0..len {
        let next = fat_get(disk, geo, cluster)?;
        fat_set(disk, geo, uncertain, cluster, FAT_FREE)?;
        let _ = update_fsinfo(disk, geo, cluster, true);
        cluster = next;
    }
    Ok(())
}

/// Выделяет свободный кластер и (опционально) привязывает его к `prev`.
fn alloc_cluster(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    uncertain: &AtomicBool,
    prev: Option<u32>,
) -> Result<u32, FsError> {
    let end = geo.total_clusters + 2;
    // При последовательной записи продолжаем с соседа предыдущего кластера.
    let first = prev.map_or(2, |p| p.saturating_add(1).min(end));
    let mut fat = FatReader::new(disk, geo);
    for cluster in (first..end).chain(2..first) {
        if fat.get(cluster)? == FAT_FREE {
            fat_set(disk, geo, uncertain, cluster, FAT_EOC)?;
            if let Some(previous) = prev {
                // A durable link must never point to an entry still marked free.
                if let Err(error) = barrier(disk) {
                    uncertain.store(true, Ordering::Release);
                    return Err(error);
                }
                fat_set(disk, geo, uncertain, previous, cluster)?;
            }
            let _ = update_fsinfo(disk, geo, cluster, false);
            return Ok(cluster);
        }
    }
    Err(FsError::DiskFull)
}

fn fsinfo_count(buf: &[u8; SECTOR_SIZE]) -> Option<u32> {
    if buf[..4] != 0x4161_5252u32.to_le_bytes()
        || buf[484..488] != 0x6141_7272u32.to_le_bytes()
        || buf[508..512] != [0, 0, 0x55, 0xaa] {
        return None;
    }
    Some(u32::from_le_bytes(buf[488..492].try_into().ok()?))
}

/// FSInfo: подсказка ОС о числе свободных кластеров и следующем свободном.
/// Ошибки игнорируются — это лишь оптимизация, том остаётся консистентным.
fn update_fsinfo(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    next_free: u32,
    released: bool,
) -> Result<(), FsError> {
    if geo.fs_info_sector == 0 || geo.fs_info_sector == 0xFFFF {
        return Ok(());
    }
    let mut buf = [0u8; SECTOR_SIZE];
    read_sector(disk, geo.fs_info_sector as u64, &mut buf)?;
    let Some(free) = fsinfo_count(&buf) else { return Ok(()) };
    if free != u32::MAX {
        let adjusted = if free > geo.total_clusters { None }
            else if released { free.checked_add(1).filter(|&v| v <= geo.total_clusters) }
            else { free.checked_sub(1) }.unwrap_or(u32::MAX);
        buf[488..492].copy_from_slice(&adjusted.to_le_bytes());
    }
    let hint = if released { next_free } else if next_free + 1 < geo.total_clusters + 2 {
        next_free + 1
    } else { 2 };
    buf[492..496].copy_from_slice(&hint.to_le_bytes());
    write_sector(disk, geo.fs_info_sector as u64, &buf)
}

/// Пишет `data` в кластер по внутреннему смещению (read-modify-write для
/// частичных секторов).
fn write_cluster_range(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    cluster: u32,
    within: usize,
    data: &[u8],
) -> Result<(), FsError> {
    let base = geo.cluster_to_sector(cluster).ok_or(FsError::InvalidPath)?;
    let max_sector = geo.sectors_per_cluster as usize;

    let mut sector_index = within / SECTOR_SIZE;
    let mut sector_offset = within % SECTOR_SIZE;
    let mut done = 0usize;

    while done < data.len() {
        if sector_index >= max_sector {
            return Err(FsError::IoError);
        }
        let take = (SECTOR_SIZE - sector_offset).min(data.len() - done);
        let sector = base + sector_index as u64;
        if sector_offset == 0 && take == SECTOR_SIZE {
            write_sector(disk, sector, &data[done..done + take])?;
        } else {
            let mut buf = [0u8; SECTOR_SIZE];
            read_sector(disk, sector, &mut buf)?;
            buf[sector_offset..sector_offset + take].copy_from_slice(&data[done..done + take]);
            write_sector(disk, sector, &buf)?;
        }
        done += take;
        sector_index += 1;
        sector_offset = 0;
    }
    Ok(())
}

/// Пишет `data` по смещению `offset` в файл, начиная с `*start`.
///
/// Цепочка продлевается аллокацией кластеров; `*start` обновляется, если файл
/// был пустым. Возвращает конечную позицию и последний записанный кластер.
fn write_range(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    uncertain: &AtomicBool,
    start: &mut u32,
    offset: u64,
    data: &[u8],
) -> Result<(u64, u32), FsError> {
    if data.is_empty() {
        return Ok((offset, *start));
    }
    let cluster_size = geo.cluster_size as u64;

    let mut cluster = if *start == 0 {
        let first = alloc_cluster(disk, geo, uncertain, None)?;
        *start = first;
        first
    } else {
        *start
    };

    // Дойти до кластера, содержащего `offset`.
    let mut index = 0u64;
    while index < offset / cluster_size {
        let next = fat_get(disk, geo, cluster)?;
        cluster = if is_end_of_chain(next) {
            alloc_cluster(disk, geo, uncertain, Some(cluster))?
        } else {
            next
        };
        index += 1;
    }

    let mut done = 0usize;
    let mut position = offset;
    while done < data.len() {
        let within = (position % cluster_size) as usize;
        let chunk = (cluster_size as usize - within).min(data.len() - done);
        write_cluster_range(disk, geo, cluster, within, &data[done..done + chunk])?;
        done += chunk;
        position += chunk as u64;

        if done < data.len() {
            let next = fat_get(disk, geo, cluster)?;
            cluster = if is_end_of_chain(next) {
                alloc_cluster(disk, geo, uncertain, Some(cluster))?
            } else {
                next
            };
        }
    }
    Ok((offset + data.len() as u64, cluster))
}

// ==========================================
// Каталоги
// ==========================================

/// Запись каталога вместе с её адресом на диске: нужна для обновления
/// `first_cluster`/`file_size` без повторного поиска.
#[derive(Clone, Copy)]
pub struct DirSlot {
    entry: FatDirEntry,
    // At most twenty LFN entries and the alias span three 512-byte sectors.
    lfn_count: u8,
    name_sectors: [u64; 3],
    pub sector: u64,
    pub offset: usize,
}

fn entry_bytes(entry: &FatDirEntry) -> [u8; 32] {
    unsafe { core::ptr::read(entry as *const FatDirEntry as *const [u8; 32]) }
}

/// Visit records in disk order. Keep only one sector and one bounded LFN.
fn visit_dir(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    dir_cluster: u32,
    cancel: bool,
    decode_names: bool,
    mut visit: impl FnMut(DirSlot, &str) -> Result<(), FsError>,
) -> Result<(), FsError> {
    const MAX_LFN_ENTRIES: usize = 20; // ceil(255 UTF-16 units / 13)
    if dir_cluster == 0 { return Err(FsError::IoError); }
    let mut fat = FatReader::new(disk, geo);
    let mut cluster = dir_cluster;
    // Validate the entire chain before reading records, even if EOF is early.
    // Ownership traversal has already validated it (including mirrors).
    let len = fat.walk(dir_cluster, cancel, |_| Ok(()))?;
    let mut lfn = [[0u16; 13]; MAX_LFN_ENTRIES];
    let mut lfn_len = 0;
    let mut name_sectors = [0; 3];
    let mut sector_index = 0;
    let mut expected = 0;
    let mut checksum = 0;
    let mut name = String::new();
    if decode_names {
        name.try_reserve_exact(MAX_LFN_ENTRIES * 13 * 3).map_err(|_| FsError::ResourceLimit)?;
    }
    for _ in 0..len {
        let base = geo.cluster_to_sector(cluster).ok_or(FsError::InvalidPath)?;
        for index in 0..geo.sectors_per_cluster as u64 {
            if cancel && crate::poll_cancel() { return Err(FsError::Cancelled); }
            let sector = base + index;
            let mut buf = [0u8; SECTOR_SIZE];
            read_sector(disk, sector, &mut buf)?;

            for offset in (0..SECTOR_SIZE).step_by(32) {
                let entry: FatDirEntry =
                    unsafe { core::ptr::read(buf[offset..].as_ptr() as *const FatDirEntry) };

                if entry.is_end() {
                    if lfn_len != 0 { return Err(FsError::IoError); }
                    return Ok(());
                }
                if entry.is_free() {
                    if lfn_len != 0 { return Err(FsError::IoError); }
                    continue;
                }
                if lfn_len == 0 { sector_index = 0; }
                else if offset == 0 { sector_index += 1; }
                *name_sectors.get_mut(sector_index).ok_or(FsError::IoError)? = sector;
                if entry.is_long_name() {
                    let ordinal = buf[offset];
                    if lfn_len == 0 {
                        expected = ordinal ^ 0x40;
                        checksum = buf[offset + 13];
                        if expected > MAX_LFN_ENTRIES as u8 { return Err(FsError::IoError); }
                    }
                    if expected == 0 || ordinal != (expected | if lfn_len == 0 { 0x40 } else { 0 })
                        || buf[offset + 12] != 0 || buf[offset + 13] != checksum
                        || buf[offset + 26..offset + 28] != [0, 0] {
                        return Err(FsError::IoError);
                    }
                    expected -= 1;
                    if decode_names {
                        for (i, position) in [(1usize, 11usize), (14, 26), (28, 32)]
                            .into_iter().flat_map(|(from, to)| (from..to).step_by(2)).enumerate()
                        {
                            lfn[lfn_len][i] = u16::from_le_bytes([
                                buf[offset + position], buf[offset + position + 1],
                            ]);
                        }
                    }
                    lfn_len += 1;
                    continue;
                }

                let lfn_count = lfn_len as u8;
                let has_lfn = lfn_count != 0;
                if has_lfn && (expected != 0 || checksum != lfn_checksum(&entry.name)) {
                    return Err(FsError::IoError);
                }
                if decode_names {
                    name.clear();
                    if has_lfn {
                        let mut units = lfn[..lfn_len].iter().rev().flatten().copied();
                        let mut length = 0;
                        for c in char::decode_utf16(units.by_ref().take_while(|&u| u != 0)) {
                            let c = c.map_err(|_| FsError::IoError)?;
                            length += c.len_utf16();
                            name.push(c);
                        }
                        if length <= (lfn_len - 1) * 13 || length > 255 || units.any(|u| u != 0xffff)
                            || validate_name(&name).is_err() { return Err(FsError::IoError); }
                    } else { entry.append_name(&mut name); }
                }
                lfn_len = 0;

                // 0x08 = volume label: в листинг не попадает.
                if entry.attributes & FatDirEntry::ATTR_VOLUME_ID == 0 {
                    visit(DirSlot { entry, sector, offset, lfn_count, name_sectors }, &name)?;
                }
            }
        }
        cluster = fat.get(cluster)?;
    }
    if lfn_len != 0 { return Err(FsError::IoError); }
    Ok(())
}

fn is_dot_entry(slot: &DirSlot) -> bool {
    slot.entry.is_directory() && slot.lfn_count == 0
        && matches!(&slot.entry.name, b".          " | b"..         ")
}

impl FatReader<'_> {
    fn entry_chain(&mut self, slot: &DirSlot, cancel: bool, visit: impl FnMut(u32) -> Result<(), FsError>) -> Result<(), FsError> {
        let clusters = self.walk(slot.entry.get_cluster(), cancel, visit)?;
        if (slot.entry.is_directory() && clusters == 0)
            || u64::from(slot.entry.file_size) > u64::from(clusters) * u64::from(self.geo.cluster_size) {
            return Err(FsError::IoError);
        }
        Ok(())
    }
}

/// Establish exclusive ownership before allocating, editing or freeing clusters.
/// A chain ending in a free entry would otherwise allow the allocator to reuse
/// storage still referenced by a directory entry. Include directories and
/// allocated file tails beyond EOF. Ignore only actual FAT dot records.
fn validate_ownership(disk: &IoSlot<Box<dyn DiskIo>>, geo: &Fat32Geo, cancel: bool) -> Result<(), FsError> {
    ownership_bitmap(disk, geo, cancel, false).map(|_| ())
}

fn ownership_bitmap(
    disk: &IoSlot<Box<dyn DiskIo>>, geo: &Fat32Geo, cancel: bool, diagnostic: bool,
) -> Result<Vec<u8>, FsError> {
    // Keep a bounded budget on a kernel with a 64 MiB heap. Refuse writes
    // when ownership cannot be established within it. RO needs no bitmap.
    const MAX_BITMAP_BYTES: usize = 8 * 1024 * 1024;
    const MAX_PENDING_DIRS: usize = 65_536;
    let len = (geo.total_clusters as usize).div_ceil(8);
    if len > MAX_BITMAP_BYTES { return Err(FsError::ResourceLimit); }
    let mut seen = Vec::new();
    seen.try_reserve_exact(len).map_err(|_| FsError::ResourceLimit)?;
    seen.resize(len, 0u8);
    let mut mark = |cluster: u32| {
        let index = (cluster - 2) as usize;
        let bit = 1 << (index % 8);
        let byte = &mut seen[index / 8];
        if *byte & bit != 0 {
            return Err(if diagnostic { FsError::CrossLink(cluster) } else { FsError::IoError });
        }
        *byte |= bit;
        Ok(())
    };

    let mut fat = FatReader::new(disk, geo);
    fat.check_mirrors = true;
    fat.walk(geo.root_cluster, cancel, &mut mark)?;
    let mut dirs = Vec::new();
    dirs.try_reserve(1).map_err(|_| FsError::ResourceLimit)?;
    dirs.push(geo.root_cluster);
    while let Some(start) = dirs.pop() {
        visit_dir(disk, geo, start, cancel, diagnostic, |slot, _| {
            if is_dot_entry(&slot) { return Ok(()); }
            fat.entry_chain(&slot, cancel, &mut mark)?;
            if slot.entry.is_directory() {
                if dirs.len() == MAX_PENDING_DIRS { return Err(FsError::ResourceLimit); }
                dirs.try_reserve(1).map_err(|_| FsError::ResourceLimit)?;
                dirs.push(slot.entry.get_cluster());
            }
            Ok(())
        })?;
    }
    Ok(seen)
}

fn find_in_dir(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    dir_cluster: u32,
    name: &str,
) -> Result<Option<DirSlot>, FsError> {
    // VFS passes normalized paths. Internal FAT dot records are never
    // addressable as regular slots by direct filesystem callers either.
    if matches!(name, "." | "..") || name.contains('\0') {
        return Err(FsError::InvalidPath);
    }
    let short = to_83(name);
    let mut found = None;
    visit_dir(disk, geo, dir_cluster, false, true, |slot, entry_name| {
        if same_name(entry_name, name) || Some(slot.entry.name) == short {
            if found.replace(slot).is_some() { return Err(FsError::IoError); }
        }
        Ok(())
    })?;
    Ok(found)
}

/// Ищет путь и возвращает запись с адресом. `/` возвращает корень.
fn find_path(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    path: &str,
) -> Result<Option<DirSlot>, FsError> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(Some(DirSlot {
            entry: FatDirEntry {
                name: [b' ', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                attributes: FatDirEntry::ATTR_DIRECTORY,
                reserved: 0,
                creation_time_tenths: 0,
                creation_time: 0,
                creation_date: 0,
                last_access_date: 0,
                first_cluster_high: (geo.root_cluster >> 16) as u16,
                write_time: 0,
                write_date: 0,
                first_cluster_low: (geo.root_cluster & 0xFFFF) as u16,
                file_size: 0,
            },
            lfn_count: 0,
            name_sectors: [0; 3],
            sector: 0,
            offset: 0,
        }));
    }

    let mut current = geo.root_cluster;
    for (index, part) in parts.iter().enumerate() {
        let Some(slot) = find_in_dir(disk, geo, current, part)? else {
            return Ok(None);
        };
        if index + 1 == parts.len() {
            return Ok(Some(slot));
        }
        if !slot.entry.is_directory() {
            return Err(FsError::NotADirectory);
        }
        current = slot.entry.get_cluster();
    }
    Ok(None)
}

/// Кластер каталога, в котором лежит `path`, и имя файла (для создания).
fn parent_cluster(
    disk: &IoSlot<Box<dyn DiskIo>>,
    geo: &Fat32Geo,
    path: &str,
) -> Result<(u32, String), FsError> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some((name, dirs)) = parts.split_last() else {
        return Err(FsError::InvalidPath);
    };

    let mut current = geo.root_cluster;
    for part in dirs {
        let Some(slot) = find_in_dir(disk, geo, current, part)? else {
            return Err(FsError::NotFound);
        };
        if !slot.entry.is_directory() {
            return Err(FsError::NotADirectory);
        }
        current = slot.entry.get_cluster();
    }
    Ok((current, String::from(*name)))
}

/// Преобразование имени в 8.3 (верхний регистр, выравнивание пробелами).
fn to_83(name: &str) -> Option<[u8; 11]> {
    if name.ends_with('.') { return None; }
    let upper = name.to_ascii_uppercase();
    let (base, ext) = match upper.rfind('.') {
        Some(position) => (&upper[..position], &upper[position + 1..]),
        None => (&upper[..], ""),
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return None;
    }

    let mut out = [b' '; 11];
    for (index, byte) in base.bytes().enumerate() {
        if !is_valid_83(byte) {
            return None;
        }
        out[index] = byte;
    }
    for (index, byte) in ext.bytes().enumerate() {
        if !is_valid_83(byte) {
            return None;
        }
        out[8 + index] = byte;
    }
    Some(out)
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name.ends_with(['.', ' ']) || name.encode_utf16().count() > 255
        || name.chars().any(|c| c < ' ' || "/\\:*?\"<>|".contains(c) || c as u32 == 0xffff) {
        return Err(FsError::InvalidPath);
    }
    Ok(())
}

fn same_name(a: &str, b: &str) -> bool {
    a.chars().flat_map(char::to_uppercase).eq(b.chars().flat_map(char::to_uppercase))
}

fn short_alias(fs: &Fat32Fs, dir: u32, name: &str) -> Result<[u8; 11], FsError> {
    validate_name(name)?;
    if let Some(raw) = to_83(name) { return Ok(raw); }
    let (stem, ext) = name.rsplit_once('.').filter(|(s, _)| !s.is_empty()).unwrap_or((name, ""));
    let sanitize = |c: char| {
        if matches!(c, ' ' | '.') { return None; }
        Some(if c.is_ascii() && is_valid_83(c as u8) { c.to_ascii_uppercase() } else { '_' })
    };
    let mut base: String = stem.chars().filter_map(sanitize).take(6).collect();
    if base.is_empty() { base.push('_'); }
    let ext: String = ext.chars().filter_map(sanitize).take(3).collect();
    for n in 1..=999999 {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let suffix = alloc::format!("~{n}");
        let mut alias = String::from(&base[..base.len().min(8 - suffix.len())]);
        alias.push_str(&suffix);
        if !ext.is_empty() { alias.push('.'); alias.push_str(&ext); }
        if find_in_dir(&fs.disk, &fs.geo, dir, &alias)?.is_none() {
            return to_83(&alias).ok_or(FsError::InvalidPath);
        }
    }
    Err(FsError::ResourceLimit)
}

fn lfn_checksum(short_name: &[u8; 11]) -> u8 {
    short_name.iter().fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}

fn lfn_records(name: &str, short_name: &[u8; 11]) -> Result<Vec<[u8; 32]>, FsError> {
    const POSITIONS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    validate_name(name)?;
    let units: Vec<u16> = name.encode_utf16().collect();
    let count = units.len().div_ceil(13);
    let mut records = Vec::new();
    records.try_reserve_exact(count).map_err(|_| FsError::ResourceLimit)?;
    let checksum = lfn_checksum(short_name);
    for ordinal in (1..=count).rev() {
        let mut record = [0xff; 32];
        record[0] = ordinal as u8 | if ordinal == count { 0x40 } else { 0 };
        record[11] = FatDirEntry::ATTR_LONG_NAME;
        record[12] = 0;
        record[13] = checksum;
        record[26] = 0;
        record[27] = 0;
        let start = (ordinal - 1) * 13;
        for i in 0..13 {
            let unit = if start + i < units.len() {
                units[start + i]
            } else if start + i == units.len() {
                0
            } else {
                0xffff
            };
            record[POSITIONS[i]..POSITIONS[i] + 2].copy_from_slice(&unit.to_le_bytes());
        }
        records.push(record);
    }
    Ok(records)
}

fn is_valid_83(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'()-@^_`{}~".contains(&byte)
}

/// Дата/время в формате FAT (DOS): дата с 1980 года, время с шагом 2 секунды.
fn dos_now() -> (u16, u16) {
    let info = crate::timer::clock_info();
    let Some(rtc) = info.rtc else {
        return (0, 0);
    };
    let year = (rtc.year as u16).clamp(1980, 2107) - 1980;
    let date = (year << 9) | ((rtc.month as u16) << 5) | rtc.day as u16;
    let time =
        ((rtc.hour as u16) << 11) | ((rtc.minute as u16) << 5) | ((rtc.second as u16) / 2);
    (date, time)
}

/// Обновляет `first_cluster`/`file_size` записи каталога.
fn set_entry(
    disk: &IoSlot<Box<dyn DiskIo>>,
    slot: &DirSlot,
    cluster: u32,
    size: u32,
) -> Result<FatDirEntry, FsError> {
    let (updated, buf) = prepare_entry(disk, slot, cluster, size)?;
    write_sector(disk, slot.sector, &buf)?;
    Ok(updated)
}

fn prepare_entry(
    disk: &IoSlot<Box<dyn DiskIo>>,
    slot: &DirSlot,
    cluster: u32,
    size: u32,
) -> Result<(FatDirEntry, [u8; SECTOR_SIZE]), FsError> {
    let mut buf = [0u8; SECTOR_SIZE];
    read_sector(disk, slot.sector, &mut buf)?;
    let entry = &mut buf[slot.offset..slot.offset + 32];
    if entry[..11] != slot.entry.name || entry[11] & 0x18 != 0 {
        return Err(FsError::Busy);
    }
    if entry[11] & 1 != 0 { return Err(FsError::ReadOnly); }
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    let (date, time) = dos_now();
    entry[24..26].copy_from_slice(&date.to_le_bytes());
    entry[22..24].copy_from_slice(&time.to_le_bytes());
    let updated = unsafe { core::ptr::read_unaligned(entry.as_ptr().cast::<FatDirEntry>()) };
    Ok((updated, buf))
}

fn check_writable_slot(disk: &IoSlot<Box<dyn DiskIo>>, slot: &DirSlot) -> Result<(), FsError> {
    if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
    let mut buf = [0; SECTOR_SIZE];
    read_sector(disk, slot.sector, &mut buf)?;
    let current = &buf[slot.offset..slot.offset + 32];
    if current[..11] == slot.entry.name && current[11] & 1 != 0 {
        return Err(FsError::ReadOnly);
    }
    if current != entry_bytes(&slot.entry) { return Err(FsError::Busy); }
    Ok(())
}

struct PreparedDirSlot {
    sector: u64,
    offset: usize,
    buf: [u8; SECTOR_SIZE],
    prefix: Vec<(u64, [u8; SECTOR_SIZE])>,
    // An extension is kept unlinked until the new entry is durable.
    growth: Option<(u32, u32)>, // (previous tail, new cluster)
}

impl PreparedDirSlot {
    fn existing(sector: u64, offset: usize, buf: [u8; SECTOR_SIZE]) -> Self {
        Self { sector, offset, buf, prefix: Vec::new(), growth: None }
    }

    fn publish(self, fs: &Fat32Fs, staged: u32, cancel: bool) -> Result<(), CommitError> {
        let writing = "publishing destination; outcome uncertain";
        let mut started = false;
        let result: Result<(), CommitError> = (|| {
            // Multi-sector LFN suffixes stay hidden behind the original EOF.
            if !self.prefix.is_empty() {
                for (sector, buf) in self.prefix.iter().skip(1) {
                    write_sector(&fs.disk, *sector, buf).map_err(|e| CommitError::new(e, "staging LFN"))?;
                }
                write_sector(&fs.disk, self.sector, &self.buf).map_err(|e| CommitError::new(e, "staging alias"))?;
            } else if self.growth.is_some() {
                // Nothing can reach this sector until the FAT link is written.
                write_sector(&fs.disk, self.sector, &self.buf)
                    .map_err(|e| CommitError::new(e, "initializing directory extension"))?;
            }
            barrier(&fs.disk).map_err(|e| CommitError::new(e, "flushing staged destination data"))?;
            let mut begin = || {
                if cancel && crate::poll_cancel() { return Err(FsError::Cancelled); }
                started = true;
                Ok(())
            };
            if let Some((tail, new)) = self.growth {
                // FAT reads (including all mirrors) may fail before any write.
                let result = fat_set_before_write(&fs.disk, &fs.geo, &fs.uncertain, tail, new, begin);
                result.map_err(|e| CommitError::new(e, if started { writing } else { "before publishing destination" }))?;
            } else {
                begin().map_err(|e| CommitError::new(e, "before publishing destination"))?;
                let (sector, buf) = self.prefix.first().map_or((self.sector, &self.buf), |(s, b)| (*s, b));
                write_sector(&fs.disk, sector, buf)
                    .map_err(|e| CommitError::new(e, writing))?;
            }
            barrier(&fs.disk).map_err(|e| CommitError::new(e, writing))
        })();
        result.map_err(|mut error| {
            // Once publication is submitted, neither staged cluster can be
            // freed based on an error: a live directory may now reach them.
            if started {
                fs.uncertain.store(true, Ordering::Release);
            } else {
                let growth = self.growth.map_or(Ok(()), |(_, new)| fs.discard(new));
                error.cleanup = growth.and(fs.discard(staged)).err();
            }
            error
        })
    }
}

// Reuse deleted runs within one sector. For longer runs, keep the first
// EOF intact until all subsequent sectors and the new EOF are durable.
fn prepare_name(fs: &Fat32Fs, dir: u32, name: &str, alias: [u8; 11]) -> Result<PreparedDirSlot, FsError> {
    if to_83(name).is_some() { return find_free_slot(fs, dir); }
    let records = lfn_records(name, &alias)?;
    let mut prefix = Vec::new();
    prefix.try_reserve_exact(2).map_err(|_| FsError::ResourceLimit)?;
    let mut cluster = dir;
    let mut eof = false;
    let mut used = 0;
    let mut fat = FatReader::new(&fs.disk, &fs.geo);
    let len = fat.walk(dir, true, |_| Ok(()))?;
    for index in 0..len + 2 {
        let base = fs.geo.cluster_to_sector(cluster).ok_or(FsError::IoError)?;
        for i in 0..u64::from(fs.geo.sectors_per_cluster) {
            if crate::poll_cancel() { return Err(FsError::Cancelled); }
            let sector = base + i;
            let mut buf = [0; SECTOR_SIZE];
            read_sector(&fs.disk, sector, &mut buf)?;
            for offset in (0..SECTOR_SIZE).step_by(32) {
                if !eof && buf[offset] == 0xe5 && offset + (records.len() + 1) * 32 <= SECTOR_SIZE
                    && (0..=records.len()).all(|k| buf[offset + k * 32] == 0xe5) {
                    for (dest, record) in buf[offset..].chunks_exact_mut(32).zip(&records) {
                        dest.copy_from_slice(record);
                    }
                    return Ok(PreparedDirSlot::existing(sector, offset + records.len() * 32, buf));
                }
                eof |= buf[offset] == 0;
                if !eof { continue; }
                if used == records.len() {
                    if offset + 32 < SECTOR_SIZE { buf[offset + 32] = 0; }
                    else {
                        let next = if i + 1 < u64::from(fs.geo.sectors_per_cluster) { Some(sector + 1) }
                            else { fs.geo.cluster_to_sector(fat.get(cluster)?) };
                        if let Some(next) = next { write_sector(&fs.disk, next, &[0; SECTOR_SIZE])?; }
                    }
                    return Ok(PreparedDirSlot { sector, offset, buf, prefix, growth: None });
                }
                buf[offset..offset + 32].copy_from_slice(&records[used]);
                used += 1;
            }
            if eof { prefix.push((sector, buf)); }
        }
        if index + 1 < len { cluster = fat.get(cluster)?; }
        else {
            // Link only a fully zeroed extension. A failure after linking can
            // leave spare directory capacity, never a reachable partial name.
            let new = alloc_cluster(&fs.disk, &fs.geo, &fs.uncertain, None)?;
            let start = fs.geo.cluster_to_sector(new).ok_or(FsError::IoError)?;
            let init = (|| {
                for i in 0..u64::from(fs.geo.sectors_per_cluster) {
                    write_sector(&fs.disk, start + i, &[0; SECTOR_SIZE])?;
                }
                barrier(&fs.disk)
            })();
            if let Err(e) = init { fs.discard(new)?; return Err(e); }
            fat_set(&fs.disk, &fs.geo, &fs.uncertain, cluster, new)?;
            barrier(&fs.disk)?;
            cluster = new;
            fat = FatReader::new(&fs.disk, &fs.geo);
        }
    }
    Err(FsError::DiskFull)
}

/// Находит свободный слот или готовит ещё не привязанный кластер каталога.
fn find_free_slot(
    fs: &Fat32Fs,
    dir_cluster: u32,
) -> Result<PreparedDirSlot, FsError> {
    let (disk, geo, uncertain) = (&fs.disk, &fs.geo, &fs.uncertain);
    if dir_cluster == 0 { return Err(FsError::IoError); }
    let mut fat = FatReader::new(disk, geo);
    let len = fat.walk(dir_cluster, false, |_| Ok(()))?;
    let mut cluster = dir_cluster;
    let mut last = cluster;

    for _ in 0..len {
        last = cluster;
        let base = geo.cluster_to_sector(cluster).ok_or(FsError::InvalidPath)?;
        for index in 0..geo.sectors_per_cluster as u64 {
            let mut buf = [0u8; SECTOR_SIZE];
            read_sector(disk, base + index, &mut buf)?;
            for offset in (0..SECTOR_SIZE).step_by(32) {
                if buf[offset] == 0xE5 { return Ok(PreparedDirSlot::existing(base + index, offset, buf)); }
                if buf[offset] == 0x00 {
                    // Preserve EOF when consuming the terminator. Same-sector
                    // updates are published together. Otherwise write the new
                    // terminator while still hidden behind the old one, and let
                    // the caller's pre-publication barrier make it durable.
                    if offset + 32 < SECTOR_SIZE {
                        buf[offset + 32] = 0;
                    } else {
                        let next_sector = if index + 1 < u64::from(geo.sectors_per_cluster) {
                            Some(base + index + 1)
                        } else {
                            let next = fat.get(cluster)?;
                            if is_end_of_chain(next) { None } else {
                                Some(geo.cluster_to_sector(next).ok_or(FsError::IoError)?)
                            }
                        };
                        if let Some(sector) = next_sector {
                            let mut next_buf = [0; SECTOR_SIZE];
                            read_sector(disk, sector, &mut next_buf)?;
                            if next_buf[0] != 0 {
                                next_buf[0] = 0;
                                write_sector(disk, sector, &next_buf)?;
                            }
                        }
                    }
                    return Ok(PreparedDirSlot::existing(base + index, offset, buf));
                }
            }
        }
        cluster = fat.get(cluster)?;
    }

    // Подготовка вне цепочки: старое содержимое свободного кластера
    // не должно стать записями каталога, даже если обнуление оборвётся.
    let new = alloc_cluster(disk, geo, uncertain, None)?;
    let base = geo.cluster_to_sector(new).ok_or(FsError::InvalidPath)?;
    let zeros = [0u8; SECTOR_SIZE];
    // The first sector will be initialized together with the staged record.
    for index in 1..geo.sectors_per_cluster as u64 {
        if let Err(error) = write_sector(disk, base + index, &zeros) {
            fs.discard(new)?;
            return Err(error);
        }
    }
    Ok(PreparedDirSlot { sector: base, offset: 0, buf: zeros, prefix: Vec::new(), growth: Some((last, new)) })
}

// A directory slot can be reused with identical bytes (same size, timestamp
// and cluster). Track revisions while files or pending replacements exist.
#[derive(Default)]
struct Revisions(spin::Mutex<Vec<((u64, usize), Weak<AtomicU64>)>>);
struct Revision {
    current: Arc<AtomicU64>,
    seen: u64,
}
impl Revisions {
    fn watch(&self, slot: &DirSlot) -> Revision {
        let key = (slot.sector, slot.offset);
        let mut entries = self.0.lock();
        entries.retain(|(_, weak)| weak.strong_count() != 0);
        let current = entries.iter().find(|(k, _)| *k == key)
            .and_then(|(_, weak)| weak.upgrade()).unwrap_or_else(|| {
                let current = Arc::new(AtomicU64::new(0));
                entries.push((key, Arc::downgrade(&current)));
                current
            });
        Revision { seen: current.load(Ordering::Acquire), current }
    }
}
impl Revision {
    fn check(&self) -> Result<(), FsError> {
        if self.current.load(Ordering::Acquire) == self.seen { Ok(()) } else { Err(FsError::Busy) }
    }
    fn advance(&mut self) {
        self.seen = self.current.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    }
}

/// FAT32-том: геометрия + диск. Один экземпляр на монтирование.
#[derive(Clone)]
pub struct Fat32Fs {
    revisions: Arc<Revisions>,
    serial: Option<u32>,
    id: Option<(usize, u64)>,
    device_ro: bool,
    disk: Arc<IoSlot<Box<dyn DiskIo>>>,
    geo: Fat32Geo,
    mounted: bool,
    read_only: bool,
    uncertain: Arc<AtomicBool>,
}

impl Fat32Fs {
    /// Только чтение (поведение по умолчанию для пользовательских томов).
    pub fn new(disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        Self::with_mode(disk, true)
    }

    /// Чтение и запись. VIBRALOG reserved for the persistent log writer;
    /// even another open of the same device (a different Arc) must be RO.
    pub fn new_rw(disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        let fs = Self::new_writable(disk)?;
        if fs.label() == LOG_VOLUME_LABEL { return Err(FsError::ReservedLogVolume); }
        fs.check_write_barrier().map_err(|error| match error {
            FsError::IoError => FsError::WriteBarrierFailed,
            error => error,
        })?;
        Ok(fs)
    }

    pub(crate) fn new_log_writer(disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        let fs = Self::new_writable(disk)?;
        if fs.label() != LOG_VOLUME_LABEL { return Err(FsError::InvalidPath); }
        Ok(fs)
    }

    fn new_writable(disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        if disk.is_read_only() { return Err(FsError::ReadOnly); }
        Self::with_mode(disk, false)
    }

    /// Check that the device accepts a durability barrier before any FAT
    /// write. Not a write probe: never issue a write just to test capability.
    pub(crate) fn check_write_barrier(&self) -> Result<(), FsError> {
        barrier(&self.disk)
    }

    fn with_mode(disk: Box<dyn DiskIo>, read_only: bool) -> Result<Self, FsError> {
        let capacity = disk.sectors_512();
        let id = disk.volume_id();
        let device_ro = disk.is_read_only();
        let shared = Arc::new(IoSlot::new(disk));

        let mut buf = [0u8; SECTOR_SIZE];
        read_sector(&shared, 0, &mut buf)?;
        let boot: Fat32BootSector = unsafe { core::ptr::read(buf.as_ptr() as *const _) };

        // FAT32: fat_size_16 == 0 и root_entry_count == 0 (корневой каталог —
        // обычная цепочка кластеров, а не фиксированная область). Если это не
        // так, перед нами FAT12/16 и раскладка data-области другая.
        // bytes_per_sector может быть 512 или 4096 (4Kn): FS-слой работает
        // в 512-байтных секторах, поэтому геометрию масштабируем.
        let sector_shift = match boot.bytes_per_sector {
            512 => 1u64,
            4096 => 8u64,
            _ => return Err(FsError::InvalidPath),
        };
        if boot.fat_size_16 != 0 || boot.root_entry_count != 0 {
            return Err(FsError::InvalidPath);
        }
        if boot.sectors_per_cluster == 0 || !boot.sectors_per_cluster.is_power_of_two() {
            return Err(FsError::InvalidPath);
        }
        // Повреждённый BPB не должен приводить к делению на ноль или чтению
        // за границей тома: проверяем ключевые поля геометрии.
        if boot.reserved_sectors == 0 || boot.fat_size_32 == 0 {
            return Err(FsError::InvalidPath);
        }
        if boot.fat_count == 0 || boot.fat_count > 4 {
            return Err(FsError::InvalidPath);
        }

        let spc_512 = (boot.sectors_per_cluster as u64)
            .checked_mul(sector_shift)
            .ok_or(FsError::InvalidPath)?;
        if spc_512 > u8::MAX as u64 {
            return Err(FsError::InvalidPath);
        }

        let fat_start = (boot.reserved_sectors as u64)
            .checked_mul(sector_shift)
            .ok_or(FsError::InvalidPath)?;
        let fat_size = (boot.fat_size_32 as u64)
            .checked_mul(sector_shift)
            .ok_or(FsError::InvalidPath)?;
        let active = (boot.ext_flags & 0x0f) as u8;
        let (active_fat_start, fat_write_count) = if boot.ext_flags & 0x80 != 0 {
            if active >= boot.fat_count { return Err(FsError::InvalidPath); }
            (fat_start + u64::from(active) * fat_size, 1)
        } else {
            (fat_start, boot.fat_count)
        };
        let data_start = fat_start + (boot.fat_count as u64 * fat_size)
            + ((boot.root_entry_count as u64 * 32 + 511) / 512);
        let cluster_size = (512u64 * spc_512) as u32;
        let total_sectors = if boot.total_sectors_16 != 0 {
            boot.total_sectors_16 as u64
        } else {
            boot.total_sectors_32 as u64
        }
        .checked_mul(sector_shift)
        .ok_or(FsError::InvalidPath)?;
        if capacity.is_some_and(|limit| total_sectors > limit) { return Err(FsError::InvalidPath); }
        let data_sectors = total_sectors.saturating_sub(data_start);
        let total_clusters = u32::try_from(data_sectors / spc_512).map_err(|_| FsError::InvalidPath)?;
        if total_clusters < 2 || total_clusters > 0x0fff_ffed
            || fat_size > u32::MAX as u64 || (total_clusters as u64 + 2) * 4 > fat_size * 512
            || boot.root_cluster < 2 || boot.root_cluster - 2 >= total_clusters {
            return Err(FsError::InvalidPath);
        }

        let fs_info_sector = (boot.fs_info_sector as u64)
            .checked_mul(sector_shift)
            .filter(|v| *v <= u16::MAX as u64 && *v < fat_start)
            .map(|v| v as u16)
            .unwrap_or(0);

        Ok(Self {
            revisions: Arc::new(Revisions::default()),
            serial: (boot._boot_signature == 0x29 && boot._volume_id != 0 && buf[510..] == [0x55, 0xaa])
                .then_some(boot._volume_id),
            id, device_ro,
            disk: shared,
            geo: Fat32Geo {
                fat_start_sector: active_fat_start,
                fat_write_count,
                fat_size: fat_size as u32,
                data_start_sector: data_start,
                sectors_per_cluster: spc_512 as u8,
                cluster_size,
                root_cluster: boot.root_cluster,
                fs_info_sector,
                total_clusters,
                volume_label: boot.volume_label,
            },
            mounted: false,
            read_only: read_only || device_ro,
            uncertain: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn geo(&self) -> &Fat32Geo {
        &self.geo
    }

    /// Физический носитель только для чтения (CD/DVD).
    pub fn device_is_read_only(&self) -> bool {
        self.device_ro
    }

    /// Метка тома из BPB (11 байт, выровнена пробелами).
    pub fn label(&self) -> [u8; 11] {
        self.geo.volume_label
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn cluster_size(&self) -> u32 {
        self.geo.cluster_size
    }

    /// Поиск файла: `(start_cluster, size, dir_slot)`.
    pub fn lookup(&self, path: &str) -> Result<Option<(u32, u32, DirSlot)>, FsError> {
        match find_path(&self.disk, &self.geo, path)? {
            Some(slot) if slot.entry.is_file() => Ok(Some((
                slot.entry.get_cluster(),
                slot.entry.file_size,
                slot,
            ))),
            Some(_) => Err(FsError::IsADirectory),
            None => Ok(None),
        }
    }

    pub(crate) fn validate_log_chain(&self, slot: &DirSlot) -> Result<(), FsError> {
        FatReader::new(&self.disk, &self.geo).entry_chain(slot, false, |_| Ok(()))
    }

    pub(crate) fn writable_log_slot(&self, slot: &DirSlot) -> Result<(), FsError> {
        if self.read_only || self.label() != LOG_VOLUME_LABEL {
            return Err(FsError::ReadOnly);
        }
        check_writable_slot(&self.disk, slot)
    }

    pub(crate) fn check_log_name(&self, slot: &DirSlot, name: &str) -> Result<(), FsError> {
        if slot.lfn_count != 0 || Some(slot.entry.name) != to_83(name) {
            return Err(FsError::InvalidPath);
        }
        self.writable_log_slot(slot)
    }

    fn check_mutation(&self, cancel: bool) -> Result<(), FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        if self.uncertain.load(Ordering::Acquire) { return Err(FsError::IoError); }
        validate_ownership(&self.disk, &self.geo, cancel)
    }

    #[cfg(not(test))]
    pub(crate) fn validate_log_volume(&self) -> Result<(), FsError> {
        self.check_mutation(false)
    }

    /// Only the persistent sink owns a writer for this volume. Recheck the
    /// directory entry before touching clusters, then report the expected
    /// record if publication starts, even if the final barrier fails.
    pub(crate) fn write_log_at(
        &mut self, slot: &DirSlot, offset: u64, data: &[u8], publication: &mut Option<DirSlot>,
    ) -> Result<(), FsError> {
        self.writable_log_slot(slot)?;
        let end = offset.checked_add(data.len() as u64)
            .and_then(|end| u32::try_from(end).ok()).ok_or(FsError::DiskFull)?;
        if offset != u64::from(slot.entry.file_size) { return Err(FsError::InvalidPath); }
        self.check_mutation(false)?;
        let original = slot.entry.get_cluster();
        let mut start = original;
        let prepared = (|| {
            write_range(&self.disk, &self.geo, &self.uncertain, &mut start, offset, data)?;
            let record = prepare_entry(&self.disk, slot, start, end)?;
            barrier(&self.disk)?;
            Ok(record)
        })();
        let (entry, buf) = match prepared {
            Ok(record) => record,
            Err(error) => {
                if original == 0 && start != 0 { self.discard(start)?; }
                return Err(error);
            }
        };
        // Do not free any chain after a failed publication: the device may
        // already have persisted the directory sector despite returning an error.
        *publication = Some(DirSlot { entry, ..*slot });
        write_sector(&self.disk, slot.sector, &buf)?;
        barrier(&self.disk)
    }

    pub(crate) fn same_log_record(a: &DirSlot, b: &DirSlot) -> bool {
        (a.sector, a.offset, entry_bytes(&a.entry)) == (b.sector, b.offset, entry_bytes(&b.entry))
    }

    /// Усекает файл до нуля (освобождая цепочку).
    pub fn truncate(&mut self, path: &str) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        if !slot.entry.is_file() {
            return Err(FsError::IsADirectory);
        }
        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        self.check_mutation(true)?;
        let (_, buf) = prepare_entry(&self.disk, &slot, 0, 0)?;
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        self.revisions.watch(&slot).advance();
        self.publish_directory_sector(slot.sector, &buf)?;
        self.reclaim(slot.entry.get_cluster())
    }

    fn publish_directory_sector(&self, sector: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), FsError> {
        let result = write_sector(&self.disk, sector, buf).and_then(|_| barrier(&self.disk));
        if result.is_err() { self.uncertain.store(true, Ordering::Release); }
        result
    }

    fn unlink_entry(&self, slot: &DirSlot) -> Result<(), FsError> {
        let count = usize::from(slot.lfn_count);
        let first = (slot.offset + 2 * SECTOR_SIZE - count * 32) % SECTOR_SIZE;
        let last = (first + count * 32) / SECTOR_SIZE;
        // Remove the alias first. Never free data until the alias deletion
        // is durable. A later error can leave orphan records requiring fsck.
        for index in (0..=last).rev() {
            let sector = slot.name_sectors[index];
            let mut buf = [0; SECTOR_SIZE];
            read_sector(&self.disk, sector, &mut buf)?;
            if index == last {
                if sector != slot.sector || buf[slot.offset..slot.offset + 32] != entry_bytes(&slot.entry) {
                    return Err(FsError::Busy);
                }
                if crate::poll_cancel() { return Err(FsError::Cancelled); }
            }
            if index == last { self.revisions.watch(slot).advance(); }
            let begin = if index == 0 { first } else { 0 };
            let end = if index == last { slot.offset + 32 } else { SECTOR_SIZE };
            for offset in (begin..end).step_by(32) { buf[offset] = 0xe5; }
            self.publish_directory_sector(sector, &buf)?;
        }
        self.reclaim(slot.entry.get_cluster())
    }

    fn reclaim(&self, start: u32) -> Result<(), FsError> {
        free_chain(&self.disk, &self.geo, &self.uncertain, start).map_err(|_| FsError::CleanupFailed)
    }

    fn discard(&self, start: u32) -> Result<(), FsError> {
        if start == 0 { return Ok(()); }
        free_chain(&self.disk, &self.geo, &self.uncertain, start).and_then(|_| barrier(&self.disk))
            .map_err(|_| FsError::StagedCleanupFailed)
    }
}

/// До публикации новая цепочка не связана с записью каталога.
struct FatWrite {
    revision: Option<Revision>,
    fs: Fat32Fs,
    path: String,
    old: Option<DirSlot>,
    start: u32,
    tail: u32,
    size: u32,
}

impl FatWrite {
    fn prepare(&self) -> Result<PreparedDirSlot, FsError> {
        if let Some(revision) = &self.revision { revision.check()?; }
        let fs = &self.fs;
        let (date, time) = dos_now();
        let (mut prepared, mut entry) = match (self.old, fs.lookup(&self.path)?) {
            (Some(old), Some((_, _, current))) if old.sector == current.sector
                && old.offset == current.offset && entry_bytes(&old.entry) == entry_bytes(&current.entry) => {
                let mut buf = [0; SECTOR_SIZE];
                read_sector(&fs.disk, old.sector, &mut buf)?;
                if buf[old.offset..old.offset + 32] != entry_bytes(&old.entry) {
                    return Err(FsError::Busy);
                }
                (PreparedDirSlot::existing(old.sector, old.offset, buf), old.entry)
            }
            (None, None) => {
                let (dir, name) = parent_cluster(&fs.disk, &fs.geo, &self.path)?;
                let alias = short_alias(fs, dir, &name)?;
                let prepared = prepare_name(fs, dir, &name, alias)?;
                let name = alias;
                (prepared, FatDirEntry {
                    name, attributes: 0x20, reserved: 0, creation_time_tenths: 0,
                    creation_time: time, creation_date: date, last_access_date: date,
                    first_cluster_high: 0, first_cluster_low: 0, write_time: time,
                    write_date: date, file_size: 0,
                })
            }
            (None, Some(_)) => return Err(FsError::AlreadyExists),
            _ => return Err(FsError::Busy),
        };
        let record = &mut prepared.buf[prepared.offset..prepared.offset + 32];
        entry.set_cluster(self.start);
        entry.file_size = self.size;
        entry.write_date = date;
        entry.write_time = time;
        record.copy_from_slice(&entry_bytes(&entry));
        Ok(prepared)
    }

    fn finish(self: Box<Self>, cancel: bool) -> Result<(), CommitError> {
        let prepared = (|| {
            self.fs.check_mutation(cancel)
                .map_err(|e| CommitError::new(e, "checking FAT ownership before publication"))?;
            self.prepare().map_err(|e| CommitError::new(e, "preparing directory record"))
        })();
        let prepared = match prepared {
            Ok(pair) => pair,
            Err(mut e) => {
                e.cleanup = self.abort().err();
                return Err(e);
            }
        };
        prepared.publish(&self.fs, self.start, cancel)?;
        if let Some(old) = self.old {
            self.fs.revisions.watch(&old).advance();
            self.fs.reclaim(old.entry.get_cluster())
                .map_err(|e| CommitError::new(e, "destination published; reclaiming old clusters"))?;
        }
        Ok(())
    }
}

impl PendingWrite for FatWrite {
    fn write(&mut self, data: &[u8]) -> Result<usize, FsError> {
        if self.fs.uncertain.load(Ordering::Acquire) { return Err(FsError::IoError); }
        if let Some(revision) = &self.revision { revision.check()?; }
        if data.len() > (u32::MAX - self.size) as usize { return Err(FsError::DiskFull); }
        if data.is_empty() { return Ok(0); }
        // Only this writer can reach the unpublished chain. Keep its head
        // for abort even if the first write fails after allocating a cluster.
        let (start, offset) = if self.size == 0 {
            (&mut self.start, 0)
        } else {
            let offset = 1 + (self.size as u64 - 1) % self.fs.geo.cluster_size as u64;
            (&mut self.tail, offset)
        };
        let (_, tail) = write_range(&self.fs.disk, &self.fs.geo, &self.fs.uncertain, start, offset, data)?;
        self.tail = tail;
        self.size += data.len() as u32;
        Ok(data.len())
    }

    fn abort(self: Box<Self>) -> Result<(), FsError> {
        self.fs.discard(self.start)
    }

    fn commit(self: Box<Self>) -> Result<(), FsError> {
        self.finish(false).map_err(|e| e.cleanup.unwrap_or(e.error))
    }

    fn commit_transfer(self: Box<Self>) -> Result<(), CommitError> {
        self.finish(true)
    }
}

/// Последовательное чтение держит только текущий кластер и сектор.
pub struct Fat32File {
    revision: Revision,
    disk: Arc<IoSlot<Box<dyn DiskIo>>>,
    geo: Fat32Geo,
    slot: DirSlot,
    start_cluster: u32,
    uncertain: Arc<AtomicBool>,
    size: u64,
    position: u64,
    cursor: (u64, u32),
    read_only: bool,
}

impl File for Fat32File {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        self.revision.check()?;
        let len = buf.len().min(self.size.saturating_sub(self.position) as usize);
        let mut done = 0;
        while done < len {
            let pos = self.position + done as u64;
            let index = pos / self.geo.cluster_size as u64;
            if index >= self.geo.total_clusters as u64 { return Err(FsError::IoError); }
            if index < self.cursor.0 { self.cursor = (0, self.start_cluster); }
            while self.cursor.0 < index {
                self.geo.cluster_to_sector(self.cursor.1).ok_or(FsError::IoError)?;
                let next = fat_get(&self.disk, &self.geo, self.cursor.1)?;
                self.cursor = (self.cursor.0 + 1, next);
            }
            let base = self.geo.cluster_to_sector(self.cursor.1).ok_or(FsError::IoError)?;
            let offset = pos as usize % self.geo.cluster_size as usize;
            let mut sector = [0; SECTOR_SIZE];
            read_sector(&self.disk, base + (offset / SECTOR_SIZE) as u64, &mut sector)?;
            let start = offset % SECTOR_SIZE;
            let n = (len - done).min(SECTOR_SIZE - start);
            buf[done..done+n].copy_from_slice(&sector[start..start+n]);
            done += n;
        }
        self.position += done as u64;
        Ok(done)
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if self.position > self.size || buf.len() as u64 > u32::MAX as u64 - self.position {
            return Err(FsError::InvalidPath);
        }
        self.revision.check()?;
        check_writable_slot(&self.disk, &self.slot)?;
        if self.uncertain.load(Ordering::Acquire) { return Err(FsError::IoError); }
        validate_ownership(&self.disk, &self.geo, false)?;
        self.revision.advance();
        let (new_end, _) = write_range(
            &self.disk,
            &self.geo,
            &self.uncertain,
            &mut self.start_cluster,
            self.position,
            buf,
        )?;
        let size = self.size.max(new_end);
        barrier(&self.disk)?;
        let entry = set_entry(&self.disk, &self.slot, self.start_cluster, size as u32)?;
        barrier(&self.disk)?;
        self.slot.entry = entry;
        self.cursor = (0, self.start_cluster);
        self.size = size;
        self.position = new_end;
        Ok(buf.len())
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError> {
        let new = match pos {
            SeekFrom::Start(o) => Some(o),
            SeekFrom::Current(o) => self.position.checked_add_signed(o),
            SeekFrom::End(o) => self.size.checked_add_signed(o),
        }.ok_or(FsError::InvalidPath)?;
        self.position = new;
        Ok(self.position)
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn size(&self) -> usize {
        self.size as usize
    }
}

impl FileSystem for Fat32Fs {
    fn name(&self) -> &str {
        "fat32"
    }

    fn allocation_report(&self, check_owners: bool) -> Result<AllocationReport, FsError> {
        let geo = &self.geo;
        let owners = check_owners.then(|| ownership_bitmap(&self.disk, geo, true, true)).transpose()?;
        let mut report = AllocationReport {
            unit_bytes: geo.cluster_size,
            total: geo.total_clusters,
            orphans: check_owners.then_some(0),
            ..AllocationReport::default()
        };
        let mut fat = FatReader::new(&self.disk, geo);
        fat.check_mirrors = true;
        for index in 0..geo.total_clusters {
            if index % 128 == 0 && crate::poll_cancel() { return Err(FsError::Cancelled); }
            match fat.get(index + 2)? {
                FAT_FREE => report.free += 1,
                0x0fff_fff7 => report.bad += 1,
                link if is_end_of_chain(link) || geo.cluster_to_sector(link).is_some() => {
                    if let (Some(map), Some(lost)) = (&owners, &mut report.orphans) {
                        if map[index as usize / 8] & (1 << (index % 8)) == 0 { *lost += 1; }
                    }
                }
                _ => return Err(FsError::IoError),
            }
        }
        if check_owners && !matches!(geo.fs_info_sector, 0 | 0xffff) {
            let mut buf = [0; SECTOR_SIZE];
            read_sector(&self.disk, u64::from(geo.fs_info_sector), &mut buf)?;
            report.free_hint = fsinfo_count(&buf).filter(|&n| n != u32::MAX);
        }
        Ok(report)
    }

    fn mount(&mut self) -> Result<(), FsError> {
        self.mounted = true;
        Ok(())
    }

    fn unmount(&mut self) -> Result<(), FsError> {
        self.disk.with(|disk| {
            if !self.read_only { disk.flush()?; }
            match disk.close() {
                // No flush is owed by an RO mount, including a stale one.
                Err(FsError::IoError) if self.read_only => Ok(()),
                result => result,
            }
        })?;
        self.mounted = false;
        Ok(())
    }

    fn is_unavailable_usb(&self) -> bool {
        self.disk.with(|disk| Ok(disk.is_unavailable_usb())).unwrap_or(false)
    }

    fn sync(&mut self, _path: &str) -> Result<(), FsError> {
        if self.read_only { Ok(()) } else { barrier(&self.disk) }
    }

    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError> {
        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        if slot.entry.is_directory() {
            return Err(FsError::IsADirectory);
        }
        if !slot.entry.is_file() {
            return Err(FsError::NotFound);
        }

        let start_cluster = slot.entry.get_cluster();
        let size = slot.entry.file_size as usize;
        FatReader::new(&self.disk, &self.geo).entry_chain(&slot, false, |_| Ok(()))?;

        Ok(Box::new(Fat32File {
            revision: self.revisions.watch(&slot),
            disk: self.disk.clone(),
            geo: self.geo,
            slot,
            start_cluster,
            uncertain: self.uncertain.clone(),
            size: size as u64,
            position: 0,
            cursor: (0, start_cluster),
            read_only: self.read_only || slot.entry.attributes & 1 != 0,
        }))
    }

    fn create(&mut self, path: &str) -> Result<Box<dyn File>, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        self.stage(path, false)?.commit()?;
        self.open(path)
    }

    fn fat_serial(&self) -> Option<u32> { self.serial }

    fn volume_id(&self) -> Option<(usize, u64)> { self.id }

    fn same_file(&self, source: &str, dest: &str) -> Result<bool, FsError> {
        if source.eq_ignore_ascii_case(dest) { return Ok(true); }
        let Some(a) = find_path(&self.disk, &self.geo, source)? else { return Ok(false); };
        let Some(b) = find_path(&self.disk, &self.geo, dest)? else { return Ok(false); };
        Ok((a.sector, a.offset) == (b.sector, b.offset)
            || (a.entry.is_directory() && b.entry.is_directory()
                && a.entry.get_cluster() == b.entry.get_cluster()))
    }

    fn check_merge_names(&self, dir: &str, entries: &[DirEntry]) -> Result<(), FsError> {
        let Some(dir) = find_path(&self.disk, &self.geo, dir)? else { return Ok(()); };
        if !dir.entry.is_directory() { return Err(FsError::NotADirectory); }
        // Precompute incoming aliases, then read the destination directory
        // once instead of rescanning it for each incoming name.
        let mut incoming = Vec::new();
        if entries.len() > 4096 { return Err(FsError::ResourceLimit); }
        incoming.try_reserve_exact(entries.len()).map_err(|_| FsError::ResourceLimit)?;
        for entry in entries.iter().filter(|entry| !matches!(entry.name.as_str(), "." | "..")) {
            incoming.push((entry.name.as_str(), to_83(&entry.name), false));
        }
        visit_dir(&self.disk, &self.geo, dir.entry.get_cluster(), true, true, |slot, name| {
            // Two incoming names may address the same existing slot via its
            // long spelling and its short alias, even after case folding.
            let mut claimed = false;
            for (incoming_name, short, seen) in &mut incoming {
                if same_name(name, incoming_name) || Some(slot.entry.name) == *short {
                    if claimed || *seen { return Err(FsError::AlreadyExists); }
                    *seen = true;
                    claimed = true;
                }
            }
            Ok(())
        })
    }

    fn check_move_source(&self, path: &str) -> Result<(), FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        let slot = find_path(&self.disk, &self.geo, path)?.ok_or(FsError::NotFound)?;
        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        Ok(())
    }

    fn check_move_volume(&self) -> Result<(), FsError> {
        self.check_mutation(true)
    }

    fn touch(&mut self, path: &str) -> Result<(), FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        let (start, size, slot) = self.lookup(path)?.ok_or(FsError::NotFound)?;
        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        self.check_mutation(false)?;
        set_entry(&self.disk, &slot, start, size).map(|_| ())
    }

    fn stage(&self, path: &str, replace: bool) -> Result<Box<dyn PendingWrite>, FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        let old = self.lookup(path)?;
        if let Some((_, _, slot)) = old {
            if !replace { return Err(FsError::AlreadyExists); }
            if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        } else {
            let (_, name) = parent_cluster(&self.disk, &self.geo, path)?;
            validate_name(&name)?;
        }
        self.check_mutation(self.label() != LOG_VOLUME_LABEL)?;
        Ok(Box::new(FatWrite {
            revision: old.map(|v| self.revisions.watch(&v.2)),
            fs: self.clone(), path: String::from(path), old: old.map(|v| v.2), start: 0, tail: 0, size: 0,
        }))
    }

    fn rename(&mut self, source: &str, dest: &str) -> Result<(), FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        let (_, _, slot) = self.lookup(source)?.ok_or(FsError::NotFound)?;
        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        // Staged replacement must publish fresh data before removing the source.
        if self.lookup(dest)?.is_some() { return Err(FsError::NotSupported); }
        let (from, _) = parent_cluster(&self.disk, &self.geo, source)?;
        let (to, name) = parent_cluster(&self.disk, &self.geo, dest)?;
        if from != to { return Err(FsError::NotSupported); }
        let Some(first) = slot.offset.checked_sub(usize::from(slot.lfn_count) * 32) else {
            // Changing more than one directory sector could expose an orphan
            // LFN or two aliases pointing to the same chain after a crash.
            return Err(FsError::NotSupported);
        };
        let alias = short_alias(self, to, &name)?;
        let records = if to_83(&name).is_some() { Vec::new() } else { lfn_records(&name, &alias)? };
        let needed = (records.len() + 1) * 32;
        if needed > SECTOR_SIZE { return Err(FsError::NotSupported); }
        self.check_mutation(true)?;
        let mut buf = [0; SECTOR_SIZE];
        read_sector(&self.disk, slot.sector, &mut buf)?;
        let mut entry = entry_bytes(&slot.entry);
        if buf[slot.offset..slot.offset + 32] != entry { return Err(FsError::Busy); }
        // Mark the old span free in memory. Reuse any contiguous run in this
        // sector, including the old name. Never expose stale bytes past EOF.
        for offset in (first..=slot.offset).step_by(32) { buf[offset] = 0xe5; }
        let end = (0..SECTOR_SIZE).step_by(32).find(|&i| buf[i] == 0).unwrap_or(SECTOR_SIZE);
        let start = (0..=SECTOR_SIZE - needed).step_by(32).find(|&start| {
            let after = start + needed;
            // Preserve a local end marker if the replacement consumes EOF.
            (after <= end || after < SECTOR_SIZE)
                && (start..after.min(end)).step_by(32).all(|i| buf[i] == 0xe5)
        }).ok_or(FsError::NotSupported)?;
        for (target, record) in buf[start..].chunks_exact_mut(32).zip(&records) {
            target.copy_from_slice(record);
        }
        let after = start + needed;
        entry[..11].copy_from_slice(&alias);
        entry[12] &= !0x18; // clear the previous alias's lowercase flags
        buf[after - 32..after].copy_from_slice(&entry);
        if after > end { buf[after] = 0; }
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        self.revisions.watch(&slot).advance();
        self.publish_directory_sector(slot.sector, &buf)
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        if slot.entry.is_directory() {
            return Err(FsError::IsADirectory);
        }

        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        self.check_mutation(true)?;
        self.unlink_entry(&slot)
    }

    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }

        let (dir_cluster, name) = parent_cluster(&self.disk, &self.geo, path)?;
        let name83 = short_alias(self, dir_cluster, &name)?;

        // Уже существует (файл или каталог) — это не ошибка драйвера, но и не
        // повод перезаписывать чужую цепочку кластеров.
        if find_in_dir(&self.disk, &self.geo, dir_cluster, &name)?.is_some() {
            return Err(FsError::AlreadyExists);
        }

        // Каталог обязан занимать хотя бы один кластер: в нём живут записи
        // `.` и `..`, без них том считается повреждённым (chkdsk/fsck).
        self.check_mutation(true)?;
        let new_cluster = alloc_cluster(&self.disk, &self.geo, &self.uncertain, None)?;
        let base = self
            .geo
            .cluster_to_sector(new_cluster)
            .ok_or(FsError::InvalidPath)?;

        let (date, time) = dos_now();
        let make_entry = |raw_name: [u8; 11], cluster: u32| FatDirEntry {
            name: raw_name,
            attributes: FatDirEntry::ATTR_DIRECTORY,
            reserved: 0,
            creation_time_tenths: 0,
            creation_time: time,
            creation_date: date,
            last_access_date: date,
            first_cluster_high: (cluster >> 16) as u16,
            write_time: time,
            write_date: date,
            first_cluster_low: (cluster & 0xFFFF) as u16,
            file_size: 0,
        };

        // `.` указывает на сам каталог, `..` — на родителя. Для каталога в
        // корне FAT32 `..` обязан содержать кластер 0, а не номер корневого
        // кластера: иначе том не проходит проверку консистентности.
        let dot = make_entry(*b".          ", new_cluster);
        let parent_for_dotdot = if dir_cluster == self.geo.root_cluster {
            0
        } else {
            dir_cluster
        };
        let dotdot = make_entry(*b"..         ", parent_for_dotdot);

        let mut buf = [0u8; SECTOR_SIZE];
        buf[0..32].copy_from_slice(&entry_bytes(&dot));
        buf[32..64].copy_from_slice(&entry_bytes(&dotdot));
        let prepared = (|| {
            write_sector(&self.disk, base, &buf)?;
            let zeros = [0u8; SECTOR_SIZE];
            for index in 1..self.geo.sectors_per_cluster as u64 {
                write_sector(&self.disk, base + index, &zeros)?;
            }
            prepare_name(self, dir_cluster, &name, name83)
        })();
        let mut prepared = match prepared {
            Ok(value) => value,
            Err(error) => {
                self.discard(new_cluster)?;
                return Err(error);
            }
        };
        let entry = make_entry(name83, new_cluster);
        prepared.buf[prepared.offset..prepared.offset + 32].copy_from_slice(&entry_bytes(&entry));
        prepared.publish(self, new_cluster, true).map_err(|e| e.cleanup.unwrap_or(e.error))
    }

    fn rmdir(&mut self, path: &str) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }

        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        if !slot.entry.is_directory() {
            return Err(FsError::NotADirectory);
        }

        let cluster = slot.entry.get_cluster();
        // Корневой каталог удалить нельзя: у него нет записи в родителе, и
        // освобождение его цепочки сделало бы том нечитаемым.
        if cluster == self.geo.root_cluster || cluster < 2 {
            return Err(FsError::PermissionDenied);
        }

        // Каталог удаляется только пустым. Записи `.` и `..` пустотой не
        // считаются — иначе `rmdir` сносил бы непустые каталоги, оставляя
        // их содержимое в виде потерянных кластеров.
        visit_dir(&self.disk, &self.geo, cluster, false, false, |entry, _| {
            if is_dot_entry(&entry) { Ok(()) } else { Err(FsError::NotEmpty) }
        })?;

        if slot.entry.attributes & 1 != 0 { return Err(FsError::ReadOnly); }
        self.check_mutation(true)?;
        self.unlink_entry(&slot)
    }

    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        let cluster = if path == "/" || path.is_empty() {
            self.geo.root_cluster
        } else {
            if !slot.entry.is_directory() {
                return Err(FsError::NotADirectory);
            }
            slot.entry.get_cluster()
        };

        let mut result = Vec::new();
        // readdir returns a Vec by contract. Bound that allocation, including
        // vector growth slack and name storage, even for corrupt FAT images.
        const MAX_LIST_BYTES: usize = 256 * 1024;
        let mut bytes = 0;
        visit_dir(&self.disk, &self.geo, cluster, false, true, |entry, name| {
            if name == "." || name == ".." || name.is_empty() {
                return Ok(());
            }
            bytes += 2 * core::mem::size_of::<DirEntry>() + name.len();
            if bytes > MAX_LIST_BYTES { return Err(FsError::ResourceLimit); }
            result.try_reserve(1).map_err(|_| FsError::ResourceLimit)?;
            let mut owned = String::new();
            owned.try_reserve_exact(name.len()).map_err(|_| FsError::ResourceLimit)?;
            owned.push_str(name);
            let file_type = if entry.entry.is_directory() {
                FileType::Directory
            } else {
                FileType::File
            };
            let perms = if entry.entry.is_directory() { 0o755 } else { 0o644 };
            result.push(DirEntry {
                name: owned,
                file_type,
                size: entry.entry.file_size as usize,
                permissions: Permissions::new(perms),
                uid: 0,
                gid: 0,
            });
            Ok(())
        })?;
        Ok(result)
    }

    fn exists(&self, path: &str) -> bool {
        matches!(find_path(&self.disk, &self.geo, path), Ok(Some(_)))
    }

    fn stat(&self, path: &str) -> Result<FileMetadata, FsError> {
        let Some(slot) = find_path(&self.disk, &self.geo, path)? else {
            return Err(FsError::NotFound);
        };
        // Имя берём из пути: у записи может быть LFN, а get_name() вернёт 8.3.
        let name = String::from(path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("/"));
        let file_type = if slot.entry.is_directory() {
            FileType::Directory
        } else {
            FileType::File
        };
        let perms = if slot.entry.is_directory() { 0o755 } else { 0o644 };

        Ok(FileMetadata {
            name,
            file_type,
            size: slot.entry.file_size as usize,
            permissions: Permissions::new(perms),
            uid: 0,
            gid: 0,
            created: super::fat_timestamp::decode(slot.entry.creation_date, slot.entry.creation_time, Some(slot.entry.creation_time_tenths)),
            modified: super::fat_timestamp::decode(slot.entry.write_date, slot.entry.write_time, None),
        })
    }
}
