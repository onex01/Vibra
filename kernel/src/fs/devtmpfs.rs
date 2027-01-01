// devtmpfs — виртуальная ФС для устройств

use super::disk::{DiskIo, SECTOR_SIZE};
use super::disk_manager::DiskEntry;
use super::vfs::*;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

#[cfg(test)]
#[path = "devtmpfs_tests.rs"]
mod tests;

const CHAR_DEVICES: [&str; 4] = ["null", "zero", "random", "urandom"];
const CHAR_MODE: u16 = 0o666;
const BLOCK_MODE: u16 = 0o444;

fn char_mode(name: &str) -> u16 {
    if matches!(name, "random" | "urandom") { 0o444 } else { CHAR_MODE }
}

fn block_size(entry: &DiskEntry) -> Option<usize> {
    if !matches!(entry.kind, "disk" | "partition")
        || entry.sectors == 0
        || entry.name.is_empty()
        || entry.name.contains('/')
        || matches!(entry.name.as_str(), "." | "..")
        || CHAR_DEVICES.contains(&entry.name.as_str())
    {
        return None;
    }
    entry.offset.checked_add(entry.sectors)?.checked_mul(SECTOR_SIZE as u64)?;
    usize::try_from(entry.sectors.checked_mul(SECTOR_SIZE as u64)?).ok()
}

fn device_entry(name: &str, size: usize, mode: u16) -> DirEntry {
    DirEntry {
        name: String::from(name),
        file_type: FileType::Device,
        size,
        permissions: Permissions::new(mode),
        uid: 0,
        gid: 0,
    }
}

pub struct DevTmpFs { mounted: bool }

impl DevTmpFs {
    pub fn new() -> Self { Self { mounted: false } }
}

impl FileSystem for DevTmpFs {
    fn name(&self) -> &str { "devtmpfs" }
    fn mount(&mut self) -> Result<(), FsError> { self.mounted = true; Ok(()) }
    fn unmount(&mut self) -> Result<(), FsError> { self.mounted = false; Ok(()) }

    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError> {
        let name = path.trim_start_matches('/');
        match name {
            "" => Err(FsError::IsADirectory),
            "null" => Ok(Box::new(NullDev)),
            "zero" => Ok(Box::new(ZeroDev)),
            "random" | "urandom" => Ok(Box::new(RandomDev)),
            _ => {
                let manager = super::get_disk_manager().lock();
                let index = manager.find_by_name(name).ok_or(FsError::NotFound)?;
                let entry = &manager.entries()[index];
                let size = block_size(entry).ok_or(FsError::NotFound)?;
                let disk = manager.open(index)?;
                Ok(Box::new(BlockDev {
                    name: entry.name.clone(),
                    disk,
                    size,
                    position: 0,
                }))
            }
        }
    }

    fn create(&mut self, _: &str) -> Result<Box<dyn File>, FsError> { Err(FsError::ReadOnly) }
    fn remove(&mut self, _: &str) -> Result<(), FsError> { Err(FsError::ReadOnly) }
    fn mkdir(&mut self, _: &str) -> Result<(), FsError> { Err(FsError::ReadOnly) }
    fn rmdir(&mut self, _: &str) -> Result<(), FsError> { Err(FsError::ReadOnly) }

    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        if !path.trim_start_matches('/').is_empty() {
            return Err(if self.exists(path) { FsError::NotADirectory } else { FsError::NotFound });
        }
        let manager = super::get_disk_manager().lock();
        Ok(CHAR_DEVICES.iter().map(|name| device_entry(name, 0, char_mode(name)))
            .chain(manager.entries().iter().filter_map(|entry| {
                Some(device_entry(&entry.name, block_size(entry)?, BLOCK_MODE))
            }))
            .collect())
    }

    fn exists(&self, path: &str) -> bool {
        self.node_info(path).is_ok()
    }

    fn stat(&self, path: &str) -> Result<FileMetadata, FsError> {
        let (file_type, size, mode) = self.node_info(path)?;
        Ok(FileMetadata {
            name: String::from(path),
            file_type,
            permissions: Permissions::new(mode),
            size, uid: 0, gid: 0, created: 0, modified: 0,
        })
    }
}

impl DevTmpFs {
    fn node_info(&self, path: &str) -> Result<(FileType, usize, u16), FsError> {
        let name = path.trim_start_matches('/');
        if name.is_empty() {
            return Ok((FileType::Directory, 0, 0o555));
        }
        if CHAR_DEVICES.contains(&name) {
            return Ok((FileType::Device, 0, char_mode(name)));
        }
        let manager = super::get_disk_manager().lock();
        let index = manager.find_by_name(name).ok_or(FsError::NotFound)?;
        let size = block_size(&manager.entries()[index]).ok_or(FsError::NotFound)?;
        Ok((FileType::Device, size, BLOCK_MODE))
    }
}

struct BlockDev {
    name: String,
    disk: Box<dyn DiskIo>,
    size: usize,
    position: u64,
}

impl BlockDev {
    fn check_registration(&self) -> Result<(), FsError> {
        // The window owns its SharedDisk, so its registration ID cannot be
        // reused while the handle is open. Never reopen by name or index.
        let manager = super::get_disk_manager().lock();
        let index = manager.find_by_name(&self.name).ok_or(FsError::IoError)?;
        let entry = &manager.entries()[index];
        if self.disk.volume_id() != Some((entry.disk.id(), entry.offset))
            || block_size(entry) != Some(self.size)
        {
            return Err(FsError::IoError);
        }
        Ok(())
    }
}

impl File for BlockDev {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        let count = buf.len().min((self.size as u64).saturating_sub(self.position) as usize);
        if count == 0 {
            return Ok(0);
        }
        self.check_registration()?;

        // DiskIo::read always takes 512-byte units, including on 4Kn and ATAPI.
        // Only partial sectors need a scratch buffer; the window bounds the rest.
        let mut scratch = [0; SECTOR_SIZE];
        let mut done = 0;
        while done < count {
            let position = self.position + done as u64;
            let sector = position / SECTOR_SIZE as u64;
            let offset = (position % SECTOR_SIZE as u64) as usize;
            let remaining = count - done;
            let len = if offset == 0 && remaining >= SECTOR_SIZE {
                let len = remaining / SECTOR_SIZE * SECTOR_SIZE;
                self.disk.read(sector, &mut buf[done..done + len])?;
                len
            } else {
                let len = remaining.min(SECTOR_SIZE - offset);
                self.disk.read(sector, &mut scratch)?;
                buf[done..done + len].copy_from_slice(&scratch[offset..offset + len]);
                len
            };
            done += len;
        }
        self.position += count as u64;
        Ok(count)
    }

    fn write(&mut self, _: &[u8]) -> Result<usize, FsError> { Err(FsError::ReadOnly) }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError> {
        self.position = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => (self.size as u64).checked_add_signed(offset),
        }.ok_or(FsError::InvalidPath)?;
        Ok(self.position)
    }

    fn position(&self) -> u64 { self.position }
    fn size(&self) -> usize { self.size }
}

// Устройства

struct NullDev;
impl File for NullDev {
    fn read(&mut self, _: &mut [u8]) -> Result<usize, FsError> { Ok(0) }
    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError> { Ok(buf.len()) }
    fn seek(&mut self, _: SeekFrom) -> Result<u64, FsError> { Ok(0) }
    fn position(&self) -> u64 { 0 }
    fn size(&self) -> usize { 0 }
}

struct ZeroDev;
impl File for ZeroDev {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        for b in buf.iter_mut() { *b = 0; }
        Ok(buf.len())
    }
    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError> { Ok(buf.len()) }
    fn seek(&mut self, _: SeekFrom) -> Result<u64, FsError> { Ok(0) }
    fn position(&self) -> u64 { 0 }
    fn size(&self) -> usize { 0 }
}

struct RandomDev;
impl File for RandomDev {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        crate::random::fill(buf).map_err(|_| FsError::IoError)?;
        Ok(buf.len())
    }
    // There is no entropy pool to seed. Reject unsupported writes explicitly.
    fn write(&mut self, _: &[u8]) -> Result<usize, FsError> { Err(FsError::ReadOnly) }
    fn seek(&mut self, _: SeekFrom) -> Result<u64, FsError> { Ok(0) }
    fn position(&self) -> u64 { 0 }
    fn size(&self) -> usize { 0 }
}
