//! Durable append position for one log file on one disk registration.

use crate::fs::fat32::{DirSlot, Fat32Fs};
use crate::fs::{FileSystem, FsError};

#[derive(Clone, Copy)]
struct Position {
    slot: DirSlot,
    written: u64,
    cursor: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Progress {
    committed: Position,
    // The directory update may have reached the disk despite an I/O error.
    pending: Option<Position>,
}

impl Progress {
    pub(super) fn new(slot: DirSlot, size: u32, cursor: usize) -> Self {
        Self { committed: Position { slot, written: size.into(), cursor }, pending: None }
    }

    pub(super) fn written(self) -> u64 { self.committed.written }
    pub(super) fn cursor(self) -> usize { self.committed.cursor }
    pub(super) fn needs_reconcile(self) -> bool { self.pending.is_some() }

    /// Check the actual record, not just its length or name. Only call on
    /// the original disk registration/partition. A successful barrier is
    /// needed before trusting a directory entry from a volatile drive cache.
    pub(super) fn reconcile(&mut self, fs: &mut Fat32Fs, file: &str) -> Result<(), FsError> {
        if self.pending.is_some() { fs.sync("/")?; }
        let (_, _, current) = fs.lookup(file)?.ok_or(FsError::NotFound)?;
        fs.check_log_name(&current, file)?;
        fs.validate_log_chain(&current)?;
        if let Some(next) = self.pending {
            if Fat32Fs::same_log_record(&next.slot, &current) {
                self.committed = next;
                self.pending = None;
                return Ok(());
            }
        }
        if !Fat32Fs::same_log_record(&self.committed.slot, &current) { return Err(FsError::IoError); }
        self.pending = None;
        Ok(())
    }

    pub(super) fn append(
        &mut self, fs: &mut Fat32Fs, data: &[u8], next: usize, capacity: u64,
    ) -> Result<(), FsError> {
        if self.pending.is_some() { return Err(FsError::IoError); }
        let count = data.len().min(capacity.saturating_sub(self.written()) as usize);
        if count == 0 { return Err(FsError::DiskFull); }
        let mut publication = None;
        let result = fs.write_log_at(&self.committed.slot, self.written(), &data[..count], &mut publication);
        if let Some(slot) = publication {
            // Once full there is no room to write the rest, even after a
            // topology change. Don't advance the RAM cursor past omitted bytes.
            let position = Position {
                slot, written: self.written() + count as u64,
                cursor: if count == data.len() { next } else { self.cursor() },
            };
            if result.is_ok() { self.committed = position; }
            else { self.pending = Some(position); }
        }
        result?;
        if count < data.len() { return Err(FsError::DiskFull); }
        Ok(())
    }
}
