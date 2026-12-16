// fs/partition.rs — разбор таблиц разделов (MBR и GPT) + окно в диск.
//
// Зачем это нужно: FAT32/NTFS/EXT живут не на «голом» диске, а на разделе.
// Драйвер файловой системы должен видеть сектор 0 как начало СВОЕГО раздела.
// PartitionDisk делает именно это: транслирует номера секторов, добавляя
// смещение раздела, и не даёт выйти за его границы.

use super::disk::{DiskIo, SharedDisk};
use super::vfs::FsError;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use alloc::format;

/// Тип раздела (определяется по таблице разделов, а не по содержимому).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PartKind {
    /// Раздел с ФС (FAT/NTFS/EXT — конкретика определится при монтировании).
    Data,
    /// EFI System Partition (FAT32 по спецификации).
    Efi,
    /// Linux-раздел (ext2/3/4, XFS...).
    Linux,
    /// Неизвестный/служебный раздел.
    Unknown,
}

impl PartKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PartKind::Data => "data",
            PartKind::Efi => "efi",
            PartKind::Linux => "linux",
            PartKind::Unknown => "unknown",
        }
    }
}

/// Описание раздела.
#[derive(Debug, Clone)]
pub struct Partition {
    pub index: u16,
    pub start_lba: u64,
    pub sectors: u64,
    pub kind: PartKind,
    pub label: String,
}

impl Partition {
    /// The window must fit both the device and the byte-based diagnostics.
    pub(crate) fn fits(&self, capacity: u64) -> bool {
        self.index != 0 && self.start_lba != 0 && self.sectors != 0
            && self.start_lba.checked_add(self.sectors)
                .is_some_and(|end| end <= capacity && end <= u64::MAX / 512)
    }
}

/// Окно в родительский диск: сектор 0 окна = `offset` родительского диска.
///
/// ЕДИНИЦА ИЗМЕРЕНИЯ: `offset` и `sectors` всегда в 512-байтных секторах,
/// независимо от размера логического сектора устройства. Раньше здесь
/// смешивались 512-байтные сектора таблицы разделов и `sector_size()`
/// (4096 на 4Kn), из-за чего окно раздела уезжало в 8 раз дальше и ФС
/// читалась как «unknown».
pub struct PartitionDisk {
    inner: SharedDisk,
    offset: u64,
    sectors: u64,
}

impl PartitionDisk {
    pub fn new(inner: SharedDisk, offset: u64, sectors: u64) -> Self {
        Self { inner, offset, sectors }
    }

    pub fn sectors(&self) -> u64 { self.sectors }

    fn check(&self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        if buf.is_empty() || buf.len() % 512 != 0 { return Err(FsError::InvalidPath); }
        let len_sectors = (buf.len() / 512) as u64;
        let end = sector.checked_add(len_sectors).ok_or(FsError::IoError)?;
        if end > self.sectors {
            return Err(FsError::IoError);
        }
        Ok(())
    }
}

impl DiskIo for PartitionDisk {
    fn flush(&mut self) -> Result<(), FsError> { self.inner.flush() }
    fn is_unavailable_usb(&self) -> bool { self.inner.is_unavailable_usb() }
    fn volume_id(&self) -> Option<(usize, u64)> {
        Some((self.inner.id(), self.offset))
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.check(sector, buf)?;
        let target = self.offset.checked_add(sector).ok_or(FsError::IoError)?;
        self.inner.read(target, buf)
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        self.check(sector, buf)?;
        let target = self.offset.checked_add(sector).ok_or(FsError::IoError)?;
        self.inner.write(target, buf)
    }

    fn sector_size(&self) -> usize {
        self.inner.sector_size()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        // LBA — в логических секторах устройства, а `offset` — в 512-байтных.
        let ss = self.sector_size() as u64;
        if ss == 0 || ss % 512 != 0 { return Err(FsError::InvalidPath); }
        let relative = lba.checked_mul(ss / 512).ok_or(FsError::IoError)?;
        self.read(relative, buf)
    }
}

// ==========================================
// CRC32 (нужен для проверки GPT)
// ==========================================

fn crc32(data: &[u8]) -> u32 {
    !crc32_update(u32::MAX, data)
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    match buf.get(off..off + 4) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}

fn u64_at(buf: &[u8], off: usize) -> u64 {
    match buf.get(off..off + 8) {
        Some(s) => u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]),
        None => 0,
    }
}

/// Сравнить GPT GUID в записи с эталоном.
fn guid_eq(buf: &[u8], off: usize, guid: &[u8; 16]) -> bool {
    matches!(buf.get(off..off + 16), Some(s) if s == guid)
}

/// GPT-имена хранятся в UTF-16LE.
fn utf16_name(buf: &[u8], off: usize, max_chars: usize) -> String {
    let mut s = String::new();
    for i in 0..max_chars {
        let Some(raw) = buf.get(off + i * 2..off + i * 2 + 2) else {
            break;
        };
        let c = u16::from_le_bytes([raw[0], raw[1]]);
        if c == 0 { break; }
        s.push(char::from_u32(c as u32).unwrap_or('?'));
    }
    s
}

// ==========================================
// MBR
// ==========================================

/// MBR: 4 записи по 16 байт с offset 446, сигнатура 0x55AA в 510.
///
/// Поддерживаются extended-разделы (типы 0x05/0x0F/0x85): логические разделы
/// нумеруются с 5 и идут цепочкой EBR. Без этого два NTFS-раздела на MBR-
/// диске оставались «unknown», потому что в primary-записях лежал только
/// контейнер extended.
fn kind_from_mbr(ptype: u8) -> PartKind {
    match ptype {
        // FAT12/16/32 и скрытые варианты.
        0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E | 0x11 | 0x14 | 0x16 | 0x1B | 0x1C
        | 0x1E => PartKind::Data,
        // NTFS/exFAT.
        0x07 | 0x17 | 0x27 => PartKind::Data,
        0x83 => PartKind::Linux,
        0xEF => PartKind::Efi,
        _ => PartKind::Unknown,
    }
}

/// Прочитать MBR/EBR по LBA устройства (не по 512-байтному смещению).
///
/// На 4Kn-диске LBA из таблицы разделов — это номер 4096-байтного блока,
/// поэтому читать нужно через `read_lba`, иначе таблица берётся не с того
/// места.
fn read_mbr_sector(disk: &mut dyn DiskIo, lba: u64) -> Result<[u8; 512], FsError> {
    let ss = disk.sector_size().max(512);
    let mut buf = vec![0u8; ss];
    disk.read_lba(lba, &mut buf)?;
    if buf[510] != 0x55 || buf[511] != 0xAA {
        return Err(FsError::InvalidPath);
    }
    let mut sector = [0u8; 512];
    sector.copy_from_slice(&buf[..512]);
    Ok(sector)
}

fn mbr_entry(sector: &[u8], index: usize) -> (u8, u64, u64) {
    let off = 446 + index * 16;
    let ptype = sector[off + 4];
    let start = u32_at(sector, off + 8) as u64;
    let sectors = u32_at(sector, off + 12) as u64;
    (ptype, start, sectors)
}

fn parse_mbr(disk: &mut dyn DiskIo, sector0: &[u8], capacity: u64) -> Result<Vec<Partition>, FsError> {
    let mut parts = Vec::new();
    let mut extended_start = None;
    // MBR адресует логические сектора устройства. Внутри ядра разделы живут
    // в 512-байтных единицах, поэтому на 4Kn умножаем на 8 — как в GPT.
    let ratio = (disk.sector_size().max(512) / 512).max(1) as u64;

    if sector0[510..512] != [0x55, 0xaa] { return Ok(parts); }
    for i in 0..4usize {
        let (ptype, start, sectors) = mbr_entry(sector0, i);
        if ptype == 0 {
            continue;
        }
        // 0xEE = protective MBR. В hybrid-образе (debug ISO) рядом с ним
        // лежат обычные записи appended-разделов, поэтому не выходим сразу,
        // а просто пропускаем защитную запись.
        if ptype == 0xEE {
            continue;
        }
        if ptype == 0x05 || ptype == 0x0F || ptype == 0x85 {
            let end = start.checked_add(sectors).ok_or(FsError::InvalidPath)?;
            if start == 0 || sectors == 0 || end > capacity / ratio || extended_start.is_some() {
                return Err(FsError::InvalidPath);
            }
            extended_start = Some((start, end));
            continue;
        }

        parts.push(Partition {
            index: (i + 1) as u16,
            start_lba: start.saturating_mul(ratio),
            sectors: sectors.saturating_mul(ratio),
            kind: kind_from_mbr(ptype),
            label: String::new(),
        });
    }

    // Логические разделы внутри extended: EBR-цепочка.
    if let Some((extended, limit)) = extended_start {
        let mut ebr_lba = extended;
        let mut logical_index = 5u16;
        let mut visited = Vec::new();
        // Ограничение от зацикливания на повреждённой цепочке.
        for _ in 0..128 {
            if ebr_lba >= limit || visited.contains(&ebr_lba) { return Err(FsError::InvalidPath); }
            visited.push(ebr_lba);
            let ebr = read_mbr_sector(disk, ebr_lba)?;

            // Запись 0 — сам логический раздел (start относительно EBR).
            let (ptype, rel_start, sectors) = mbr_entry(&ebr, 0);
            if ptype != 0 {
                let start = ebr_lba.checked_add(rel_start).ok_or(FsError::InvalidPath)?;
                if rel_start == 0 || sectors == 0 || start.checked_add(sectors).is_none_or(|end| end > limit) {
                    return Err(FsError::InvalidPath);
                }
                parts.push(Partition {
                    index: logical_index,
                    start_lba: start.saturating_mul(ratio),
                    sectors: sectors.saturating_mul(ratio),
                    kind: kind_from_mbr(ptype),
                    label: String::new(),
                });
                logical_index += 1;
            }

            // Запись 1 — ссылка на следующий EBR (start относительно extended).
            let (next_type, next_rel, next_sectors) = mbr_entry(&ebr, 1);
            if next_type == 0 {
                return Ok(parts);
            }
            if !matches!(next_type, 0x05 | 0x0f | 0x85) || next_sectors == 0 || next_rel == 0 {
                return Err(FsError::InvalidPath);
            }
            ebr_lba = extended.checked_add(next_rel).ok_or(FsError::InvalidPath)?;
        }
        return Err(FsError::NotSupported);
    }

    Ok(parts)
}

// ==========================================
// GPT
// ==========================================

const GPT_SIG: &[u8; 8] = b"EFI PART";

// Microsoft basic data (FAT/NTFS/exFAT)
const GUID_MS_BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44,
    0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
// EFI System Partition
const GUID_EFI_SYSTEM: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11,
    0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];
// Linux filesystem data
const GUID_LINUX_DATA: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47,
    0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];

/// Читает GPT-заголовок (LBA 1) и массив записей разделов.
fn parse_gpt(disk: &mut dyn DiskIo) -> Result<Option<Vec<Partition>>, FsError> {
    let ss = disk.sector_size().max(512);
    let mut hdr = [0u8; 512];
    disk.read_lba(1, &mut hdr)?;
    if &hdr[0..8] != GPT_SIG { return Ok(None); }

    let header_size = u32_at(&hdr, 12) as usize;
    if !(92..=512).contains(&header_size) { return Err(FsError::InvalidPath); }

    // CRC заголовка считается при обнулённом поле CRC (offset 16..20).
    let mut copy = [0u8; 512];
    copy[..header_size].copy_from_slice(&hdr[..header_size]);
    let stored_crc = u32_at(&hdr, 16);
    copy[16..20].fill(0);
    if crc32(&copy[..header_size]) != stored_crc { return Err(FsError::InvalidPath); }

    let entries_lba = u64_at(&hdr, 72);
    let num_entries = u32_at(&hdr, 80) as usize;
    let entry_size = u32_at(&hdr, 84) as usize;
    if !(128..=4096).contains(&entry_size) || num_entries == 0 || num_entries > 1024 {
        return Err(FsError::NotSupported);
    }
    if entry_size > ss { return Err(FsError::NotSupported); }

    let mut part = [0u8; 4096];
    let mut parts = Vec::new();
    let mut entries_crc = u32::MAX;

    // Записи GPT лежат подряд в LBA-секторах устройства. На 4Kn одна
    // запись может занимать часть 4096-байтного сектора, поэтому читаем
    // по Logical Block Address, а не байтовым смещением/512.
    for i in 0..num_entries {
        let byte_offset = i * entry_size;
        let lba = entries_lba.checked_add((byte_offset / ss) as u64).ok_or(FsError::InvalidPath)?;
        let in_sector = byte_offset % ss;
        if in_sector + entry_size > ss {
            // Запись на границе секторов — читаем два сектора подряд.
            let mut two = alloc::vec![0u8; ss * 2];
            disk.read_lba(lba, &mut two[..ss])?;
            disk.read_lba(lba.checked_add(1).ok_or(FsError::InvalidPath)?, &mut two[ss..])?;
            part[..entry_size]
                .copy_from_slice(&two[in_sector..in_sector + entry_size]);
        } else {
            let mut sector = alloc::vec![0u8; ss];
            disk.read_lba(lba, &mut sector)?;
            part[..entry_size]
                .copy_from_slice(&sector[in_sector..in_sector + entry_size]);
        }
        let entry = &part[..entry_size];
        entries_crc = crc32_update(entries_crc, entry);

        // Нулевой type GUID = неиспользуемая запись.
        if entry[..16].iter().all(|&b| b == 0) { continue; }

        let first = u64_at(entry, 32);
        let last = u64_at(entry, 40);

        // GPT хранит LBA в логических секторах устройства. Внутри ядра все
        // разделы живут в 512-байтных единицах, поэтому на 4Kn умножаем на 8.
        let ratio = (ss / 512).max(1) as u64;
        let start_lba = first.checked_mul(ratio).ok_or(FsError::InvalidPath)?;
        let sectors = last.checked_sub(first).and_then(|v| v.checked_add(1))
            .and_then(|v| v.checked_mul(ratio)).ok_or(FsError::InvalidPath)?;

        let kind = if guid_eq(entry, 0, &GUID_EFI_SYSTEM) {
            PartKind::Efi
        } else if guid_eq(entry, 0, &GUID_LINUX_DATA) {
            PartKind::Linux
        } else if guid_eq(entry, 0, &GUID_MS_BASIC_DATA) {
            PartKind::Data
        } else {
            PartKind::Unknown
        };

        parts.push(Partition {
            index: (i + 1) as u16, // num_entries <= 1024
            start_lba,
            sectors,
            kind,
            label: utf16_name(entry, 56, 36),
        });
    }

    let actual_crc = !entries_crc;
    if actual_crc != u32_at(&hdr, 88) { return Err(FsError::InvalidPath); }
    Ok(Some(parts))
}

/// Разобрать таблицу разделов диска.
///
/// Возвращает пустой вектор, если таблицы нет (диск отформатирован целиком,
/// «superfloppy» FAT32) — тогда монтировать нужно сам диск. Ошибки I/O и
/// повреждённые записи не интерпретируются как отсутствие разметки.
pub fn read_partitions(disk: &mut dyn DiskIo, capacity: u64) -> Result<Vec<Partition>, FsError> {
    let mut sector0 = [0u8; 512];
    disk.read(0, &mut sector0)?;

    // Protective MBR может стоять в любой из четырёх записей (спецификация
    // требует первую, но некоторые загрузчики/утилиты кладут её иначе).
    let has_protective = sector0[510..512] == [0x55, 0xaa]
        && (0..4).any(|i| mbr_entry(&sector0, i).0 == 0xEE);

    // Сначала GPT: пробуем всегда, если есть protective MBR или валидный
    // заголовок "EFI PART" в LBA 1.
    let parts = if has_protective {
        parse_gpt(disk)?.ok_or(FsError::InvalidPath)?
    } else {
        let parts = parse_mbr(disk, &sector0, capacity)?;
        if parts.is_empty() && capacity > (disk.sector_size().max(512) / 512) as u64 {
            parse_gpt(disk)?.unwrap_or_default()
        } else {
            parts
        }
    };
    if parts.iter().any(|p| !p.fits(capacity)) { return Err(FsError::InvalidPath); }
    for (i, p) in parts.iter().enumerate() {
        if parts[..i].iter().any(|q| {
            p.start_lba < q.start_lba + q.sectors && q.start_lba < p.start_lba + p.sectors
        }) {
            return Err(FsError::InvalidPath);
        }
    }
    Ok(parts)
}

/// Семейство FAT по BPB: `fat12`, `fat16` или `fat32`.
///
/// Классификация — по числу кластеров в data-области (как в спецификации):
/// < 4085 — FAT12, < 65525 — FAT16, иначе FAT32. Строка `FAT32` в BPB
/// ненадёжна и используется только как подсказка.
fn fat_family(s: &[u8]) -> Option<&'static str> {
    if s.len() < 512 { return None; }
    let bps = u16::from_le_bytes([s[11], s[12]]) as u64;
    let spc = s[13] as u64;
    let reserved = u16::from_le_bytes([s[14], s[15]]) as u64;
    let fat_count = s[16] as u64;
    let root_entries = u16::from_le_bytes([s[17], s[18]]) as u64;
    let total16 = u16::from_le_bytes([s[19], s[20]]) as u64;
    let fat16 = u16::from_le_bytes([s[22], s[23]]) as u64;
    let total32 = u32::from_le_bytes([s[32], s[33], s[34], s[35]]) as u64;
    let fat32 = u32::from_le_bytes([s[36], s[37], s[38], s[39]]) as u64;

    if !matches!(bps, 512 | 1024 | 2048 | 4096) || spc == 0 || !spc.is_power_of_two() {
        return None;
    }
    if reserved == 0 || fat_count == 0 || fat_count > 4 {
        return None;
    }
    let fat_size = if fat16 != 0 { fat16 } else { fat32 };
    if fat_size == 0 { return None; }

    let total = if total16 != 0 { total16 } else { total32 };
    if total < reserved {
        return None;
    }

    // FAT32 определяется самой раскладкой BPB: нет 16-битного размера FAT
    // и нет фиксированного корневого каталога. Считать кластеры здесь нельзя:
    // `mkfs.fat -F 32` на маленьком томе (20–128 МиБ) даёт меньше 65525
    // кластеров, и такая ФС всё равно остаётся FAT32.
    if fat16 == 0 && fat32 != 0 && root_entries == 0 {
        return Some("fat32");
    }

    let root_dir_sectors = (root_entries * 32 + bps - 1) / bps;
    let data_start = reserved + fat_count * fat_size + root_dir_sectors;
    if data_start >= total {
        return None;
    }
    let clusters = (total - data_start) / spc;

    Some(if clusters < 4085 {
        "fat12"
    } else if clusters < 65525 {
        "fat16"
    } else {
        "fat32"
    })
}

/// Определить тип ФС по первым секторам раздела.
pub fn detect_fs_type(disk: &mut dyn DiskIo) -> &'static str {
    // Читаем 2 КиБ: NTFS/FAT/exFAT signature находятся в первом секторе,
    // ext2 superblock — по байтовому смещению 1024. На 4Kn-диске это
    // внутри первого 4096-байтного блока, поэтому нельзя просто читать
    // "сектор 2" как 512-байтный.
    let mut s = [0u8; 2048];
    // Ошибку чтения печатаем: иначе «ФС unknown» на реальной машине не
    // отличить от «сигнатуры нет» — и оба случая выглядят как молчание.
    if let Err(error) = disk.read(0, &mut s) {
        crate::println!("[FS] detect: reading sector 0 failed: {:?}", error);
        return "unknown";
    }

    // NTFS: OEM ID "NTFS    " по смещению 3.
    if &s[3..11] == b"NTFS    " { return "ntfs"; }

    // exFAT: "EXFAT   " по смещению 3.
    if &s[3..11] == b"EXFAT   " { return "exfat"; }

    // FAT: определяем семейство по BPB, а не по строке "FAT32" в поле
    // типа ФС. Некоторые тома объявляют её неверно, а FAT12/16 раньше
    // выглядели как `unknown`, и было непонятно, почему `mount` не работает.
    if s[510] == 0x55 && s[511] == 0xAA {
        if let Some(family) = fat_family(&s) {
            return family;
        }
    }

    // ISO9660: Primary Volume Descriptor в LBA 16 (2048 байт) начинается с
    // "CD001" по смещению 1. Первых 2 КиБ для этого мало — читаем отдельно.
    let mut pvd = [0u8; 2048];
    if disk.read(64, &mut pvd).is_ok() && &pvd[1..6] == b"CD001" {
        return "iso9660";
    }

    // Раздел-таблица без ФС: показываем её тип, а не "unknown". Раньше
    // `disks` писал `unknown` для диска с GPT/MBR, и было непонятно, что
    // монтировать нужно раздел (`sdb1`), а не сам диск.
    if s[510] == 0x55 && s[511] == 0xAA {
        let protective = (0..4).any(|i| s[446 + i * 16 + 4] == 0xEE);
        if protective {
            return "gpt";
        }
        let has_partition = (0..4).any(|i| s[446 + i * 16 + 4] != 0);
        if has_partition {
            return "mbr";
        }
    }

    // ext2/3/4: магия 0xEF53 в суперблоке (смещение 1024 + 56).
    if u16::from_le_bytes([s[1024 + 56], s[1024 + 57]]) == 0xEF53 {
        // Различаем поколения по feature-флагам суперблока.
        let compat = u32_at(&s, 1024 + 92);
        let incompat = u32_at(&s, 1024 + 96);
        let ro_compat = u32_at(&s, 1024 + 100);
        let is_ext4 = incompat & (0x40 | 0x80 | 0x200) != 0 // EXTENTS|64BIT|FLEX_BG
            || ro_compat & 0x200 != 0; // METADATA_CSUM
        if is_ext4 {
            return "ext4";
        }
        if compat & 0x4 != 0 {
            // HAS_JOURNAL
            return "ext3";
        }
        return "ext2";
    }

    if super::btrfs::has_magic(disk) { return "btrfs"; }
    "unknown"
}

/// Имя раздела: `sda` + `1` → `sda1`, `sr0` + `2` → `sr0p2`.
///
/// Как в Linux: если имя устройства заканчивается цифрой (sr0, nvme0n1),
/// добавляется `p`, иначе `sr02` читалось бы как отдельное устройство.
pub fn part_name(disk_name: &str, index: u16) -> String {
    let ends_with_digit = disk_name
        .as_bytes()
        .last()
        .map(|byte| byte.is_ascii_digit())
        .unwrap_or(false);
    if ends_with_digit {
        format!("{}p{}", disk_name, index)
    } else {
        format!("{}{}", disk_name, index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memdisk::MemDisk;

    #[test]
    fn malformed_mbr_never_becomes_a_usable_window_or_superfloppy() {
        let mut disk = MemDisk::fat32();
        let set_entry = |index: usize, start: u32, count: u32| {
            let mut s = disk.0.lock().unwrap();
            let off = 446 + index * 16;
            s.image[off + 4] = 0x0c;
            s.image[off + 8..off + 12].copy_from_slice(&start.to_le_bytes());
            s.image[off + 12..off + 16].copy_from_slice(&count.to_le_bytes());
        };
        set_entry(0, 120, 8);
        assert_eq!(read_partitions(&mut disk.clone(), 128).unwrap()[0].start_lba, 120);
        set_entry(1, 125, 3);
        assert!(read_partitions(&mut disk.clone(), 128).is_err()); // overlaps
        set_entry(1, 129, 1);
        assert!(read_partitions(&mut disk.clone(), 128).is_err()); // outside disk
        set_entry(1, 0, 1);
        assert!(read_partitions(&mut disk.clone(), 128).is_err());
        disk.0.lock().unwrap().fail_read = Some(0);
        assert!(matches!(read_partitions(&mut disk, 128), Err(FsError::IoError)));
    }

    #[test]
    fn gpt_indices_do_not_alias_after_255_and_crc_is_checked() {
        let mut disk = MemDisk::fat32();
        {
            let mut s = disk.0.lock().unwrap();
            s.image.resize(1024 * 512, 0);
            s.image[..128 * 512].fill(0);
            s.image[450] = 0xee;
            s.image[510..512].copy_from_slice(&[0x55, 0xaa]);
            let (prefix, rest) = s.image.split_at_mut(1024);
            let entries = &mut rest[..257 * 128];
            for (i, start) in [(0, 500u64), (255, 510), (256, 520)] {
                let entry = &mut entries[i * 128..][..128];
                entry[0] = 1;
                entry[32..40].copy_from_slice(&start.to_le_bytes());
                entry[40..48].copy_from_slice(&start.to_le_bytes());
            }
            let hdr = &mut prefix[512..][..92];
            hdr[..8].copy_from_slice(GPT_SIG);
            hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
            hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
            hdr[80..84].copy_from_slice(&257u32.to_le_bytes());
            hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
            hdr[88..92].copy_from_slice(&crc32(entries).to_le_bytes());
            let crc = crc32(hdr);
            hdr[16..20].copy_from_slice(&crc.to_le_bytes());
        }
        let parts = read_partitions(&mut disk, 1024).unwrap();
        let names: Vec<_> = parts.iter().map(|p| part_name("sdaa", p.index)).collect();
        assert_eq!(names, ["sdaa1", "sdaa256", "sdaa257"]);
        assert!(read_partitions(&mut disk, 520).is_err());
        disk.0.lock().unwrap().image[1024 + 128] ^= 0x80;
        assert!(read_partitions(&mut disk, 1024).is_err());
    }
}

