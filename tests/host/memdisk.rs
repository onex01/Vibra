use crate::fs::{DiskIo, FsError};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct MemDisk(pub Arc<Mutex<State>>);

pub struct State {
    pub image: Vec<u8>,
    pub reads: usize,
    pub writes: usize,
    pub read_only: bool,
    pub unavailable_usb: bool,
    pub fail_read: Option<u64>,
    pub fail_read_once: Option<u64>,
    pub fail_write: Option<u64>,
    pub fail_after_write: Option<u64>,
    pub fail_flush: Option<usize>,
    pub on_flush: Option<(usize, fn(&mut State))>,
    pub durable: Option<Vec<u8>>,
    pub flushes: usize,
    pub sector_size: usize,
}

impl MemDisk {
    // Компактный синтетический BPB. FAT в секторе 1, корень в секторе 2.
    pub fn fat32() -> Self {
        let mut image = vec![0; 128 * 512];
        image[11..13].copy_from_slice(&512u16.to_le_bytes());
        image[13] = 1;
        image[14] = 1;
        image[16] = 1;
        image[32] = 128;
        image[36] = 1;
        image[44] = 2;
        image[510..512].copy_from_slice(&[0x55, 0xaa]);
        image[512..524].fill(0xff);
        Self(Arc::new(Mutex::new(State {
            image,
            reads: 0,
            writes: 0,
            read_only: false,
            unavailable_usb: false,
            fail_read: None,
            fail_read_once: None,
            fail_write: None,
            fail_after_write: None,
            fail_flush: None,
            on_flush: None,
            durable: None,
            flushes: 0,
            sector_size: 512,
        })))
    }
    pub fn snapshot(&self) -> Vec<u8> {
        self.0.lock().unwrap().image.clone()
    }
}

fn range(sector: u64, len: usize) -> Result<std::ops::Range<usize>, FsError> {
    let start = (sector as usize).checked_mul(512).ok_or(FsError::IoError)?;
    Ok(start..start.checked_add(len).ok_or(FsError::IoError)?)
}

impl DiskIo for MemDisk {
    fn sectors_512(&self) -> Option<u64> {
        Some((self.0.lock().unwrap().image.len() / 512) as u64)
    }
    fn flush(&mut self) -> Result<(), FsError> {
        let mut state = self.0.lock().unwrap();
        state.flushes += 1;
        if state.unavailable_usb { return Err(FsError::IoError); }
        if let Some((n, callback)) = state.on_flush {
            if n == state.flushes { callback(&mut state); }
        }
        if state.fail_flush == Some(state.flushes) { return Err(FsError::IoError); }
        if state.durable.is_some() { state.durable = Some(state.image.clone()); }
        Ok(())
    }
    fn sector_size(&self) -> usize {
        self.0.lock().unwrap().sector_size
    }
    fn is_read_only(&self) -> bool {
        self.0.lock().unwrap().read_only
    }
    fn is_unavailable_usb(&self) -> bool { self.0.lock().unwrap().unavailable_usb }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.read(
            lba.checked_mul((self.sector_size() / 512) as u64)
                .ok_or(FsError::IoError)?,
            buf,
        )
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let mut s = self.0.lock().unwrap();
        s.reads += 1;
        if s.fail_read_once == Some(sector) {
            s.fail_read_once = None;
            return Err(FsError::IoError);
        }
        if s.fail_read == Some(sector) {
            return Err(FsError::IoError);
        }
        buf.copy_from_slice(
            s.image
                .get(range(sector, buf.len())?)
                .ok_or(FsError::IoError)?,
        );
        Ok(())
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        let mut s = self.0.lock().unwrap();
        s.writes += 1;
        if s.read_only {
            return Err(FsError::ReadOnly);
        }
        if s.fail_write == Some(sector) {
            return Err(FsError::IoError);
        }
        s.image
            .get_mut(range(sector, buf.len())?)
            .ok_or(FsError::IoError)?
            .copy_from_slice(buf);
        if s.fail_after_write == Some(sector) {
            return Err(FsError::IoError);
        }
        Ok(())
    }
}
