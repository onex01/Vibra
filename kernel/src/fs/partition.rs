// fs/partition.rs — разбор таблиц разделов (MBR и GPT) + окно в диск.
//
// Зачем это нужно: FAT32/NTFS/EXT живут не на «голом» диске, а на разделе.
// Драйвер файловой системы должен видеть сектор 0 как начало СВОЕГО раздела.
// PartitionDisk делает именно это: транслирует номера секторов, добавляя
// смещение раздела, и не даёт выйти за его границы.

use super::disk::DiskIo;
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

// ==========================================
// CRC32 (нужен для проверки GPT)
// ==========================================

pub(super) fn crc32(data: &[u8]) -> u32 {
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
            let ebr_sector = ebr_lba.checked_mul(ratio).ok_or(FsError::InvalidPath)?;
            if ebr_lba >= limit || visited.contains(&ebr_lba) || parts.iter().any(|p| {
                ebr_sector.checked_sub(p.start_lba).is_some_and(|off| off < p.sectors)
            }) {
                return Err(FsError::InvalidPath);
            }
            visited.push(ebr_lba);
            let ebr = read_mbr_sector(disk, ebr_lba)?;

            // Запись 0 — сам логический раздел (start относительно EBR).
            let (ptype, rel_start, sectors) = mbr_entry(&ebr, 0);
            if ptype != 0 {
                let start = ebr_lba.checked_add(rel_start).ok_or(FsError::InvalidPath)?;
                let end = start.checked_add(sectors).ok_or(FsError::InvalidPath)?;
                // Цепочка может идти назад: новый раздел тоже не должен накрывать уже прочитанный EBR.
                if rel_start == 0 || sectors == 0 || end > limit
                    || visited.iter().any(|&lba| (start..end).contains(&lba))
                {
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

struct GptHeader {
    disk_guid: [u8; 16],
    current_lba: u64,
    alternate_lba: u64,
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    num_entries: usize,
    entry_size: usize,
    entries_crc: u32,
}

impl GptHeader {
    fn parse(hdr: &mut [u8]) -> Result<Self, FsError> {
        let header_size = u32_at(hdr, 12) as usize;
        if &hdr[..8] != GPT_SIG || !(92..=hdr.len()).contains(&header_size) {
            return Err(FsError::InvalidPath);
        }

        // CRC заголовка считается при обнулённом поле CRC (offset 16..20).
        let stored_crc = u32_at(hdr, 16);
        hdr[16..20].fill(0);
        if crc32(&hdr[..header_size]) != stored_crc { return Err(FsError::InvalidPath); }

        Ok(Self {
            disk_guid: hdr[56..72].try_into().map_err(|_| FsError::InvalidPath)?,
            current_lba: u64_at(hdr, 24),
            alternate_lba: u64_at(hdr, 32),
            first_usable: u64_at(hdr, 40),
            last_usable: u64_at(hdr, 48),
            entries_lba: u64_at(hdr, 72),
            num_entries: u32_at(hdr, 80) as usize,
            entry_size: u32_at(hdr, 84) as usize,
            entries_crc: u32_at(hdr, 88),
        })
    }
}

/// Читает GPT и проверяет, что ни один раздел не накрывает её метаданные.
fn parse_gpt(disk: &mut dyn DiskIo, capacity: u64) -> Result<Option<Vec<Partition>>, FsError> {
    let ss = disk.sector_size();
    if !matches!(ss, 512 | 2048 | 4096) { return Err(FsError::NotSupported); }
    let ratio = (ss / 512) as u64;
    let blocks = capacity / ratio;
    if blocks <= 1 { return Err(FsError::InvalidPath); }

    let mut hdr = vec![0u8; ss];
    disk.read_lba(1, &mut hdr)?;
    if &hdr[..8] != GPT_SIG { return Ok(None); }
    let primary = GptHeader::parse(&mut hdr)?;
    let (num_entries, entry_size) = (primary.num_entries, primary.entry_size);
    if !(128..=4096).contains(&entry_size) || num_entries == 0 || num_entries > 1024
        || !entry_size.is_power_of_two()
    {
        return Err(FsError::NotSupported);
    }

    // Массивы занимают целые логические блоки, включая последний неполный блок.
    // Концы массивов исключающие; last_usable, напротив, включающий.
    let table_blocks = (num_entries * entry_size).div_ceil(ss) as u64;
    let backup_lba = primary.alternate_lba;
    if primary.current_lba != 1 || backup_lba >= blocks
        || primary.first_usable > primary.last_usable || primary.last_usable >= backup_lba
        || primary.entries_lba <= 1
        || primary.entries_lba.checked_add(table_blocks).is_none_or(|end| end > primary.first_usable)
    {
        return Err(FsError::InvalidPath);
    }

    // Резервный массив может не примыкать к заголовку: проверяем адрес из него,
    // а не предполагаем, что массив лежит прямо перед backup_lba.
    disk.read_lba(backup_lba, &mut hdr)?;
    let backup = GptHeader::parse(&mut hdr)?;
    if backup.current_lba != backup_lba || backup.alternate_lba != 1
        || backup.disk_guid != primary.disk_guid
        || backup.first_usable != primary.first_usable || backup.last_usable != primary.last_usable
        || backup.num_entries != num_entries || backup.entry_size != entry_size
        || backup.entries_crc != primary.entries_crc || backup.entries_lba <= primary.last_usable
        || backup.entries_lba.checked_add(table_blocks).is_none_or(|end| end > backup_lba)
    {
        return Err(FsError::InvalidPath);
    }

    // Read each table block once and compare only bytes covered by the CRC.
    // A single entry can span several 512-byte blocks.
    let mut part = vec![0u8; entry_size];
    let mut mirror = vec![0u8; ss];
    let mut parts = Vec::new();
    let mut entries_crc = u32::MAX;
    let table_bytes = num_entries * entry_size;
    let mut offset = 0;
    for i in 0..num_entries {
        let mut copied = 0;
        while copied < entry_size {
            let within = offset % ss;
            if within == 0 {
                let block = (offset / ss) as u64;
                // Checked exclusive table ends above bound both additions.
                disk.read_lba(primary.entries_lba + block, &mut hdr)?;
                disk.read_lba(backup.entries_lba + block, &mut mirror)?;
                let n = ss.min(table_bytes - offset);
                if hdr[..n] != mirror[..n] { return Err(FsError::InvalidPath); }
                entries_crc = crc32_update(entries_crc, &hdr[..n]);
            }
            let n = (entry_size - copied).min(ss - within);
            part[copied..copied + n].copy_from_slice(&hdr[within..within + n]);
            copied += n;
            offset += n;
        }
        let entry = &part[..];

        // Нулевой type GUID = неиспользуемая запись.
        if entry[..16].iter().all(|&b| b == 0) { continue; }

        let first = u64_at(entry, 32);
        let last = u64_at(entry, 40);
        if first < primary.first_usable || first > last || last > primary.last_usable {
            return Err(FsError::InvalidPath);
        }
        // GPT хранит LBA в логических секторах устройства. Внутри ядра все
        // разделы живут в 512-байтных единицах, поэтому на 4Kn умножаем на 8.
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
    if actual_crc != primary.entries_crc { return Err(FsError::InvalidPath); }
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
        parse_gpt(disk, capacity)?.ok_or(FsError::InvalidPath)?
    } else {
        let parts = parse_mbr(disk, &sector0, capacity)?;
        if parts.is_empty() && capacity > (disk.sector_size().max(512) / 512) as u64 {
            parse_gpt(disk, capacity)?.unwrap_or_default()
        } else {
            parts
        }
    };
    if parts.iter().any(|p| !p.fits(capacity)) { return Err(FsError::InvalidPath); }
    // GPT entries are untrusted even when their CRC is valid. Reject aliases
    // here just like MBR/EBR so mount windows cannot expose the same sectors twice.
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
    probe_fs_type(disk).unwrap_or_else(|error| {
        crate::println!("[FS] detect: reading sector 0 failed: {:?}", error);
        "unknown"
    })
}

pub(super) fn probe_fs_type(disk: &mut dyn DiskIo) -> Result<&'static str, FsError> {
    // Читаем 2 КиБ: NTFS/FAT/exFAT signature находятся в первом секторе,
    // ext2 superblock — по байтовому смещению 1024. На 4Kn-диске это
    // внутри первого 4096-байтного блока, поэтому нельзя просто читать
    // "сектор 2" как 512-байтный.
    let mut s = [0u8; 2048];
    disk.read(0, &mut s)?;

    if &s[..8] == b"VIBRAFS1" && u32::from_le_bytes([s[8], s[9], s[10], s[11]]) == 1 {
        return Ok("vibrafs");
    }

    // NTFS: OEM ID "NTFS    " по смещению 3.
    if &s[3..11] == b"NTFS    " { return Ok("ntfs"); }

    // exFAT: "EXFAT   " по смещению 3.
    if &s[3..11] == b"EXFAT   " { return Ok("exfat"); }

    // FAT: определяем семейство по BPB, а не по строке "FAT32" в поле
    // типа ФС. Некоторые тома объявляют её неверно, а FAT12/16 раньше
    // выглядели как `unknown`, и было непонятно, почему `mount` не работает.
    if s[510] == 0x55 && s[511] == 0xAA {
        if let Some(family) = fat_family(&s) {
            return Ok(family);
        }
    }

    // ISO9660: Primary Volume Descriptor в LBA 16 (2048 байт) начинается с
    // "CD001" по смещению 1. Первых 2 КиБ для этого мало — читаем отдельно.
    let mut pvd = [0u8; 2048];
    if disk.read(64, &mut pvd).is_ok() && &pvd[1..6] == b"CD001" {
        return Ok("iso9660");
    }

    // Раздел-таблица без ФС: показываем её тип, а не "unknown". Раньше
    // `disks` писал `unknown` для диска с GPT/MBR, и было непонятно, что
    // монтировать нужно раздел (`sdb1`), а не сам диск.
    if s[510] == 0x55 && s[511] == 0xAA {
        let protective = (0..4).any(|i| s[446 + i * 16 + 4] == 0xEE);
        if protective {
            return Ok("gpt");
        }
        let has_partition = (0..4).any(|i| s[446 + i * 16 + 4] != 0);
        if has_partition {
            return Ok("mbr");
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
            return Ok("ext4");
        }
        if compat & 0x4 != 0 {
            // HAS_JOURNAL
            return Ok("ext3");
        }
        return Ok("ext2");
    }

    if super::btrfs::has_magic(disk) { return Ok("btrfs"); }
    Ok("unknown")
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
#[path = "../../../tests/host/partition.rs"]
mod tests;

