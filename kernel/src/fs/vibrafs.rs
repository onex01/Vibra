//! Minimal native read/write filesystem for Vibra, with a copy-on-write root.
//!
//! Version 1 reserves sectors 0..7 for the superblock and two directory roots.
//! Files occupy fixed extents described by a compact root table. A mutation
//! writes new file data first, then a fresh root copy, then switches the
//! superblock; old roots remain valid until the switch is durable.

use super::disk::{DiskIo, SECTOR_SIZE};
use super::vfs::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use super::slot::IoSlot;

const MAGIC: &[u8; 8] = b"VIBRAFS1";
const VERSION: u32 = 1;
const SUPERBLOCK: u64 = 0;
const ROOT_A: u64 = 1;
const ROOT_B: u64 = 5;
const ROOT_SECTORS: u64 = 4;
const DATA_START: u64 = 9;
const ROOT_MAGIC: &[u8; 8] = b"VROOT001";
const ENTRY_SIZE: usize = 64;
const ROOT_CAPACITY: usize = (ROOT_SECTORS as usize * SECTOR_SIZE - 16) / ENTRY_SIZE;

#[derive(Clone)]
struct Entry {
    name: String,
    start: u64,
    sectors: u32,
    size: u32,
}

pub struct VibraFs {
    disk: FsHandle,
    sectors: u64,
    sequence: u64,
    active_root: u64,
    entries: Vec<Entry>,
    mounted: bool,
}

#[derive(Clone)]
struct FsHandle(Arc<IoSlot<Box<dyn DiskIo>>>);

impl VibraFs {
    /// Open an existing volume. Creation/formatting is an explicit host/tool operation.
    pub fn new(mut disk: Box<dyn DiskIo>) -> Result<Self, FsError> {
        if disk.sector_size() != 512 { return Err(FsError::NotSupported); }
        let sectors = disk.sectors_512().ok_or(FsError::NotSupported)?;
        if sectors <= DATA_START { return Err(FsError::InvalidPath); }
        let mut sb = [0u8; SECTOR_SIZE];
        disk.read(SUPERBLOCK, &mut sb)?;
        if &sb[..8] != MAGIC || le32(&sb, 8) != VERSION { return Err(FsError::NotSupported); }
        let sequence = le64(&sb, 16);
        let active_root = le64(&sb, 24);
        if active_root != ROOT_A && active_root != ROOT_B { return Err(FsError::InvalidPath); }
        let root_a = Self::read_root(disk.as_mut(), ROOT_A, sectors);
        let root_b = Self::read_root(disk.as_mut(), ROOT_B, sectors);
        let entries = match (root_a, root_b) {
            (Ok(a), Ok(b)) => if a.0 >= b.0 { a.1 } else { b.1 },
            (Ok(a), Err(_)) => a.1,
            (Err(_), Ok(b)) => b.1,
            (Err(_), Err(error)) => return Err(error),
        };
        Ok(Self { disk: FsHandle(Arc::new(IoSlot::new(disk))), sectors, sequence, active_root, entries, mounted: false })
    }

    fn read_root(disk: &mut dyn DiskIo, sector: u64, capacity: u64) -> Result<(u64, Vec<Entry>), FsError> {
        let mut bytes = [0u8; ROOT_SECTORS as usize * SECTOR_SIZE];
        disk.read(sector, &mut bytes)?;
        if &bytes[..8] != ROOT_MAGIC { return Err(FsError::InvalidPath); }
        let sequence = le64(&bytes, 8);
        let count = le32(&bytes, 16) as usize;
        if count > ROOT_CAPACITY { return Err(FsError::InvalidPath); }
        let mut entries = Vec::new();
        entries.try_reserve_exact(count).map_err(|_| FsError::ResourceLimit)?;
        for index in 0..count {
            let offset = 24 + index * ENTRY_SIZE;
            let name_len = bytes[offset] as usize;
            if name_len == 0 || name_len > 40 { return Err(FsError::InvalidPath); }
            let name = core::str::from_utf8(&bytes[offset + 1..offset + 1 + name_len])
                .map_err(|_| FsError::InvalidPath)?;
            validate_name(name)?;
            let start = le64(&bytes, offset + 48);
            let sectors = le32(&bytes, offset + 56);
            let size = le32(&bytes, offset + 60);
            if sectors == 0 || size as u64 > sectors as u64 * SECTOR_SIZE as u64
                || start < DATA_START || start.checked_add(sectors as u64).is_none_or(|end| end > capacity)
            { return Err(FsError::InvalidPath); }
            entries.push(Entry { name: name.to_string(), start, sectors, size });
        }
        Ok((sequence, entries))
    }

    fn publish(&mut self, entries: &[Entry]) -> Result<(), FsError> {
        if entries.len() > ROOT_CAPACITY { return Err(FsError::DiskFull); }
        let target = if self.active_root == ROOT_A { ROOT_B } else { ROOT_A };
        let mut bytes = [0u8; ROOT_SECTORS as usize * SECTOR_SIZE];
        bytes[..8].copy_from_slice(ROOT_MAGIC);
        let sequence = self.sequence.checked_add(1).ok_or(FsError::ResourceLimit)?;
        put64(&mut bytes, 8, sequence);
        put32(&mut bytes, 16, entries.len() as u32);
        for (index, entry) in entries.iter().enumerate() {
            let offset = 24 + index * ENTRY_SIZE;
            bytes[offset] = entry.name.len() as u8;
            bytes[offset + 1..offset + 1 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            put64(&mut bytes, offset + 48, entry.start);
            put32(&mut bytes, offset + 56, entry.sectors);
            put32(&mut bytes, offset + 60, entry.size);
        }
        for index in 0..ROOT_SECTORS {
            self.disk.0.with(|disk| disk.write(target + index, &bytes[index as usize * SECTOR_SIZE..(index as usize + 1) * SECTOR_SIZE]))?;
        }
        self.disk.0.with(|disk| disk.flush())?;
        let mut sb = [0u8; SECTOR_SIZE];
        sb[..8].copy_from_slice(MAGIC);
        put32(&mut sb, 8, VERSION);
        put64(&mut sb, 16, sequence);
        put64(&mut sb, 24, target);
        self.disk.0.with(|disk| disk.write(SUPERBLOCK, &sb))?;
        self.disk.0.with(|disk| disk.flush())?;
        self.sequence = sequence;
        self.active_root = target;
        self.entries = entries.to_vec();
        Ok(())
    }

    fn allocate_extent(&self, count: u32) -> Result<u64, FsError> {
        let mut start = DATA_START;
        let mut used: Vec<(u64, u64)> = self.entries.iter()
            .map(|entry| (entry.start, entry.start + entry.sectors as u64)).collect();
        used.sort_unstable_by_key(|range| range.0);
        for (from, to) in used {
            if start.checked_add(count as u64).ok_or(FsError::DiskFull)? <= from { break; }
            start = start.max(to);
        }
        if start.checked_add(count as u64).ok_or(FsError::DiskFull)? > self.sectors { return Err(FsError::DiskFull); }
        Ok(start)
    }

    fn lookup(&self, path: &str) -> Result<&Entry, FsError> {
        let name = normalize(path)?;
        self.entries.iter().find(|entry| entry.name == name).ok_or(FsError::NotFound)
    }

    fn store_shared(disk: &FsHandle, sectors_total: u64, sequence: &mut u64, active_root: &mut u64,
        current: &mut Vec<Entry>, name: &str, data: &[u8]) -> Result<(), FsError> {
        if data.len() > u32::MAX as usize { return Err(FsError::ResourceLimit); }
        let sector_count = ((data.len().max(1) + SECTOR_SIZE - 1) / SECTOR_SIZE) as u32;
        let mut used: Vec<(u64, u64)> = current.iter().map(|entry| (entry.start, entry.start + entry.sectors as u64)).collect();
        used.sort_unstable_by_key(|range| range.0);
        let mut start = DATA_START;
        for (from, to) in used {
            if start.checked_add(sector_count as u64).ok_or(FsError::DiskFull)? <= from { break; }
            start = start.max(to);
        }
        if start.checked_add(sector_count as u64).ok_or(FsError::DiskFull)? > sectors_total { return Err(FsError::DiskFull); }
        let mut padded = alloc::vec![0u8; sector_count as usize * SECTOR_SIZE];
        padded[..data.len()].copy_from_slice(data);
        for (index, chunk) in padded.chunks_exact(SECTOR_SIZE).enumerate() {
            disk.0.with(|device| device.write(start + index as u64, chunk))?;
        }
        disk.0.with(|device| device.flush())?;
        let mut entries = current.clone();
        entries.retain(|entry| entry.name != name);
        entries.push(Entry { name: name.to_string(), start, sectors: sector_count, size: data.len() as u32 });
        let target = if *active_root == ROOT_A { ROOT_B } else { ROOT_A };
        if entries.len() > ROOT_CAPACITY { return Err(FsError::DiskFull); }
        let mut root = [0u8; ROOT_SECTORS as usize * SECTOR_SIZE];
        root[..8].copy_from_slice(ROOT_MAGIC);
        let next_sequence = sequence.checked_add(1).ok_or(FsError::ResourceLimit)?;
        put64(&mut root, 8, next_sequence);
        put32(&mut root, 16, entries.len() as u32);
        for (index, entry) in entries.iter().enumerate() {
            let offset = 24 + index * ENTRY_SIZE;
            root[offset] = entry.name.len() as u8;
            root[offset + 1..offset + 1 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            put64(&mut root, offset + 48, entry.start);
            put32(&mut root, offset + 56, entry.sectors);
            put32(&mut root, offset + 60, entry.size);
        }
        for (index, chunk) in root.chunks_exact(SECTOR_SIZE).enumerate() {
            disk.0.with(|device| device.write(target + index as u64, chunk))?;
        }
        disk.0.with(|device| device.flush())?;
        let mut sb = [0u8; SECTOR_SIZE];
        sb[..8].copy_from_slice(MAGIC);
        put32(&mut sb, 8, VERSION);
        put64(&mut sb, 16, next_sequence);
        put64(&mut sb, 24, target);
        disk.0.with(|device| device.write(SUPERBLOCK, &sb))?;
        disk.0.with(|device| device.flush())?;
        *sequence = next_sequence;
        *active_root = target;
        *current = entries;
        Ok(())
    }
}

impl FileSystem for VibraFs {
    fn name(&self) -> &str { "vibrafs" }
    fn mount(&mut self) -> Result<(), FsError> { self.mounted = true; Ok(()) }
    fn unmount(&mut self) -> Result<(), FsError> { self.disk.0.with(|disk| disk.flush())?; self.mounted = false; Ok(()) }
    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError> {
        let entry = self.lookup(path)?.clone();
        let len = entry.size as usize;
        let mut data = alloc::vec![0; len];
        if len > 0 { self.disk.0.with(|disk| disk.read(entry.start, &mut data))?; }
        Ok(Box::new(VibraFile { data, position: 0 }))
    }
    fn create(&mut self, path: &str) -> Result<Box<dyn File>, FsError> {
        let name = normalize(path)?;
        if self.entries.iter().any(|entry| entry.name == name) { return Err(FsError::AlreadyExists); }
        Self::store_shared(&self.disk, self.sectors, &mut self.sequence, &mut self.active_root, &mut self.entries, &name, &[])?;
        self.open(path)
    }
    fn stage(&self, path: &str, replace: bool) -> Result<Box<dyn PendingWrite>, FsError> {
        let name = normalize(path)?;
        let exists = self.entries.iter().any(|entry| entry.name == name);
        if exists && !replace { return Err(FsError::AlreadyExists); }
        Ok(Box::new(VibraPending { disk: self.disk.clone(), sectors: self.sectors,
            sequence: self.sequence, active_root: self.active_root, entries: self.entries.clone(), name,
            data: Vec::new() }))
    }
    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        let name = normalize(path)?;
        let mut entries = self.entries.clone();
        let index = entries.iter().position(|entry| entry.name == name).ok_or(FsError::NotFound)?;
        entries.remove(index);
        self.publish(&entries)
    }
    fn rename(&mut self, source: &str, dest: &str) -> Result<(), FsError> {
        let from = normalize(source)?;
        let to = normalize(dest)?;
        if self.entries.iter().any(|entry| entry.name == to) { return Err(FsError::AlreadyExists); }
        let mut entries = self.entries.clone();
        let entry = entries.iter_mut().find(|entry| entry.name == from).ok_or(FsError::NotFound)?;
        entry.name = to;
        self.publish(&entries)
    }
    fn mkdir(&mut self, _path: &str) -> Result<(), FsError> { Err(FsError::NotSupported) }
    fn rmdir(&mut self, _path: &str) -> Result<(), FsError> { Err(FsError::NotSupported) }
    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        if !path.is_empty() && path != "/" { return Err(FsError::NotADirectory); }
        Ok(self.entries.iter().map(|entry| DirEntry {
            name: entry.name.clone(), file_type: FileType::File, size: entry.size as usize,
            permissions: Permissions::new(0o644), uid: 0, gid: 0,
        }).collect())
    }
    fn exists(&self, path: &str) -> bool { self.lookup(path).is_ok() }
    fn stat(&self, path: &str) -> Result<FileMetadata, FsError> {
        let entry = self.lookup(path)?;
        Ok(FileMetadata { name: entry.name.clone(), file_type: FileType::File, size: entry.size as usize,
            permissions: Permissions::new(0o644), uid: 0, gid: 0, created: 0, modified: 0 })
    }
}

impl VibraFs {
    fn store(&mut self, name: &str, data: &[u8]) -> Result<(), FsError> {
        if data.len() > u32::MAX as usize { return Err(FsError::ResourceLimit); }
        let sectors = ((data.len().max(1) + SECTOR_SIZE - 1) / SECTOR_SIZE) as u32;
        let start = self.allocate_extent(sectors)?;
        let mut bytes = alloc::vec![0u8; sectors as usize * SECTOR_SIZE];
        bytes[..data.len()].copy_from_slice(data);
        for index in 0..sectors as usize {
            self.disk.0.with(|disk| disk.write(start + index as u64, &bytes[index * SECTOR_SIZE..(index + 1) * SECTOR_SIZE]))?;
        }
        self.disk.0.with(|disk| disk.flush())?;
        let mut entries = self.entries.clone();
        entries.retain(|entry| entry.name != name);
        entries.push(Entry { name: name.to_string(), start, sectors, size: data.len() as u32 });
        self.publish(&entries)
    }
}

struct VibraFile { data: Vec<u8>, position: usize }
impl File for VibraFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        let count = buf.len().min(self.data.len().saturating_sub(self.position));
        buf[..count].copy_from_slice(&self.data[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
    fn write(&mut self, _buf: &[u8]) -> Result<usize, FsError> { Err(FsError::ReadOnly) }
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError> {
        let next = match pos { SeekFrom::Start(n) => n as i128, SeekFrom::Current(n) => self.position as i128 + n as i128, SeekFrom::End(n) => self.data.len() as i128 + n as i128 };
        if next < 0 || next > self.data.len() as i128 { return Err(FsError::InvalidPath); }
        self.position = next as usize;
        Ok(self.position as u64)
    }
    fn position(&self) -> u64 { self.position as u64 }
    fn size(&self) -> usize { self.data.len() }
}

fn normalize(path: &str) -> Result<String, FsError> {
    let name = path.trim_matches('/');
    validate_name(name)?;
    Ok(name.to_string())
}
fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name.len() > 40 || name == "." || name == ".." || name.contains('/') || name.contains('\0') { Err(FsError::InvalidPath) } else { Ok(()) }
}
fn le32(bytes: &[u8], at: usize) -> u32 { u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) }
fn le64(bytes: &[u8], at: usize) -> u64 { u64::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3], bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]) }
fn put32(bytes: &mut [u8], at: usize, value: u32) { bytes[at..at + 4].copy_from_slice(&value.to_le_bytes()); }
fn put64(bytes: &mut [u8], at: usize, value: u64) { bytes[at..at + 8].copy_from_slice(&value.to_le_bytes()); }

struct VibraPending {
    name: String,
    data: Vec<u8>,
    disk: FsHandle,
    sectors: u64,
    sequence: u64,
    active_root: u64,
    entries: Vec<Entry>,
}

impl PendingWrite for VibraPending {
    fn write(&mut self, data: &[u8]) -> Result<usize, FsError> {
        self.data.try_reserve(data.len()).map_err(|_| FsError::ResourceLimit)?;
        self.data.extend_from_slice(data);
        Ok(data.len())
    }
    fn commit(self: Box<Self>) -> Result<(), FsError> {
        let mut sequence = self.sequence;
        let mut root = self.active_root;
        let mut entries = self.entries;
        VibraFs::store_shared(&self.disk, self.sectors, &mut sequence, &mut root, &mut entries, &self.name, &self.data)
    }
    fn abort(self: Box<Self>) -> Result<(), FsError> { Ok(()) }
}

