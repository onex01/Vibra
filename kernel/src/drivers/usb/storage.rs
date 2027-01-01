// USB Mass Storage — Bulk-Only Transport (BOT) + минимальный SCSI.
//
// Поддержаны команды, которых достаточно для FAT32:
//   INQUIRY, TEST UNIT READY, READ CAPACITY(10/16),
//   READ(10/16), WRITE(10/16), SYNCHRONIZE CACHE(10/16).
//
// Один SCSI-приказ = CBW (31 байт, bulk OUT) → data stage → CSW (13 байт,
// bulk IN). Сбой BOT требует Reset + ClearFeature(HALT); ненулевой
// SCSI-статус в корректном CSW обрабатывается отдельно.
//
// `UsbDisk` реализует `DiskIo`; после обнаружения transport получает
// только реестр через `fs::blockdev`. `DiskInfo` служит и для диагностики.

use super::xhci::{StorageInfo, UsbError};
use super::UsbHost;
use crate::fs::disk::DiskIo;
use crate::fs::vfs::FsError;
use crate::println;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

const CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC" little-endian
const CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS" little-endian
const SECTOR_SIZE: usize = 512;
const SYNCHRONIZE_CACHE: u8 = 0x35;
const SYNCHRONIZE_CACHE_16: u8 = 0x91;

/// A cache barrier may have to drain earlier writes before returning its CSW.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkWait {
    Normal,
    CacheStatus,
}

impl BulkWait {
    pub fn timeout_ms(self, normal_ms: u64) -> u64 {
        match self {
            Self::Normal => normal_ms,
            Self::CacheStatus => 5_000,
        }
    }
}

/// Максимум секторов в одной SCSI-команде (32 КиБ данных).
const MAX_SECTORS_PER_CMD: usize = 64;

/// Паспорт найденного накопителя.
#[derive(Clone)]
pub struct DiskInfo {
    pub connection: u64,
    pub host: UsbHost,
    pub controller: usize,
    pub slot: u8,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub sectors: u64,
    /// Секторов за одну SCSI-команду (ограничено `wMaxPacketSize` контроллера).
    pub sectors_per_cmd: usize,
    media_valid: Arc<AtomicBool>,
    last_flush: Arc<Mutex<Option<FlushOutcome>>>,
    cache_16: Arc<AtomicBool>,
}

impl DiskInfo {
    pub fn size_mb(&self) -> u64 {
        (self.sectors * SECTOR_SIZE as u64) / (1024 * 1024)
    }

    pub fn model(&self) -> String {
        let vendor = self.vendor.trim();
        let product = self.product.trim();
        if vendor.is_empty() {
            String::from(product)
        } else {
            alloc::format!("{} {}", vendor, product)
        }
    }

    fn transport(&self) -> Box<dyn DiskIo> {
        Box::new(UsbDisk {
            connection: self.connection,
            host: self.host,
            controller: self.controller,
            slot: self.slot,
            sectors_per_cmd: self.sectors_per_cmd,
            sectors: self.sectors,
            media_valid: self.media_valid.clone(),
            last_flush: self.last_flush.clone(),
            cache_16: self.cache_16.clone(),
            tag: 0,
        })
    }

    #[cfg(not(test))]
    pub(crate) fn register_disk(
        &self, registration: &crate::fs::blockdev::TransportRegistration<'_>,
    ) -> Result<crate::fs::disk::SharedDisk, FsError> {
        if !self.is_live() { return Err(FsError::IoError); }
        let slot = self.connection.checked_add(0x1000).ok_or(FsError::ResourceLimit)?;
        registration.register(slot, self.sectors, true, self.transport())
    }

    // The BOT harness exercises the transport and failure latches directly.
    #[cfg(test)]
    pub(crate) fn open(&self) -> Box<dyn DiskIo> {
        self.transport()
    }

    /// Last command outcome, retained across VIBRALOG and FAT mount opens.
    pub fn flush_status(&self) -> String {
        let outcome = *self.last_flush.lock();
        match outcome {
            None => String::from("not tested"),
            Some(FlushOutcome::Complete(op)) => alloc::format!("{}: OK", cache_name(op)),
            Some(FlushOutcome::Rejected(op, asc)) =>
                alloc::format!("{}: CHECK CONDITION 05/{asc:02x}/00 (key/ASC/ASCQ); barrier rejected, read-only until reconnect", cache_name(op)),
            Some(FlushOutcome::CheckCondition(Ok(sense))) =>
                alloc::format!("CHECK CONDITION {sense}"),
            Some(FlushOutcome::CheckCondition(Err(error))) =>
                alloc::format!("CHECK CONDITION; REQUEST SENSE failed ({error:?})"),
            Some(FlushOutcome::Bot(error)) => alloc::format!("BOT failed ({error:?})"),
        }
    }
}

/// USB-накопитель, доступный через `DiskIo`.
pub(crate) struct UsbDisk {
    connection: u64,
    host: UsbHost,
    controller: usize,
    slot: u8,
    sectors_per_cmd: usize,
    // Zero only during the initial SCSI probe. A published disk is never
    // revalidated in place: its consumers may cache partition/FS geometry.
    sectors: u64,
    media_valid: Arc<AtomicBool>,
    last_flush: Arc<Mutex<Option<FlushOutcome>>>,
    cache_16: Arc<AtomicBool>,
    tag: u32,
}

impl UsbDisk {
    #[cfg(test)]
    pub(crate) fn new(info: &StorageInfo) -> Result<(Self, DiskInfo), FsError> {
        Self::discover(info)
    }

    /// Открывает накопитель и проверяет его SCSI-командами.
    fn discover(info: &StorageInfo) -> Result<(Self, DiskInfo), FsError> {
        let mut disk = UsbDisk {
            connection: info.connection,
            host: info.host,
            controller: info.controller,
            slot: info.slot,
            sectors_per_cmd: (info.max_transfer / SECTOR_SIZE).clamp(1, MAX_SECTORS_PER_CMD),
            sectors: 0,
            media_valid: Arc::new(AtomicBool::new(true)),
            last_flush: Arc::new(Mutex::new(None)),
            cache_16: Arc::new(AtomicBool::new(false)),
            tag: 0,
        };

        disk.test_unit_ready()?; // execute handles UNIT ATTENTION

        let mut inquiry = [0u8; 36];
        disk.execute(&[0x12, 0, 0, 0, 36, 0], Some(&mut inquiry), true)?;
        let vendor = ascii_field(&inquiry[8..16]);
        let product = ascii_field(&inquiry[16..32]);
        let revision = ascii_field(&inquiry[32..36]);

        let mut capacity = [0u8; 8];
        disk.execute(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], Some(&mut capacity), true)?;
        let last_lba = u32::from_be_bytes([capacity[0], capacity[1], capacity[2], capacity[3]]);
        let block_size =
            u32::from_be_bytes([capacity[4], capacity[5], capacity[6], capacity[7]]);
        if block_size != SECTOR_SIZE as u32 {
            println!(
                "[USB-STORAGE] unsupported block size {} (expected {})",
                block_size, SECTOR_SIZE
            );
            return Err(FsError::NotSupported);
        }

        let last = if last_lba == u32::MAX {
            // SERVICE ACTION IN(16), READ CAPACITY(16), PMI=0.
            let mut cdb = [0; 16];
            cdb[..2].copy_from_slice(&[0x9e, 0x10]);
            let mut reply = [0; 32];
            cdb[10..14].copy_from_slice(&(reply.len() as u32).to_be_bytes());
            disk.execute(&cdb, Some(&mut reply), true)?;
            let last = u64::from_be_bytes(reply[..8].try_into().unwrap());
            if last < u64::from(u32::MAX) || reply[8..12] != (SECTOR_SIZE as u32).to_be_bytes() {
                return Err(FsError::NotSupported);
            }
            last
        } else { u64::from(last_lba) };
        let sectors = last.checked_add(1).filter(|&n| n <= u64::MAX / SECTOR_SIZE as u64)
            .ok_or(FsError::NotSupported)?;
        disk.sectors = sectors;
        let info = DiskInfo {
            connection: info.connection,
            host: info.host,
            controller: info.controller,
            slot: info.slot,
            vendor,
            product,
            revision,
            sectors,
            sectors_per_cmd: disk.sectors_per_cmd,
            media_valid: disk.media_valid.clone(),
            last_flush: disk.last_flush.clone(),
            cache_16: disk.cache_16.clone(),
        };
        Ok((disk, info))
    }

    fn test_unit_ready(&mut self) -> Result<(), FsError> {
        self.execute(&[0x00, 0, 0, 0, 0, 0], None, true).map(|_| ())
    }

    /// Выполняет SCSI-команду с повторами и recovery.
    ///
    /// UNIT ATTENTION is expected during discovery, before geometry is
    /// published. It is not safe to consume it and replay I/O on a live disk.
    fn execute(
        &mut self,
        cdb: &[u8],
        mut buf: Option<&mut [u8]>,
        dir_in: bool,
    ) -> Result<(), FsError> {
        const MAX_ATTEMPTS: u32 = 5;
        let probing = self.sectors == 0;
        let op = cdb[0];
        let flush = matches!(op, SYNCHRONIZE_CACHE | SYNCHRONIZE_CACHE_16);
        let mutating = flush || matches!(op, 0x2a | 0x8a);
        let mut attempt = 0u32;
        let mut reset_done = false;

        loop {
            if !self.media_valid.load(Ordering::Acquire) {
                return Err(FsError::IoError);
            }
            let result = self.bot(cdb, buf.as_deref_mut(), dir_in);
            attempt += 1;
            match result {
                Ok(_) => {
                    if flush { *self.last_flush.lock() = Some(FlushOutcome::Complete(op)); }
                    return Ok(());
                }
                Err(BotError::CheckCondition) => {
                    let sense = self.request_sense();
                    // Latch only a CURRENT, explicit rejection of our fixed
                    // whole-LUN CDB. This never turns a failure into success.
                    let rejected = match sense {
                        Ok(Sense { codes: (0x05, asc @ (0x20 | 0x24), 0), deferred: false }) if flush => Some(asc),
                        _ => None,
                    };
                    // An explicit current rejection of the whole-LUN
                    // CACHE(10) does not establish whether its whole-LUN
                    // CACHE(16) equivalent is supported. Try it only after
                    // valid current sense, never after deferred sense, a BOT
                    // failure, or an uncertain command outcome.
                    let try_16 = op == SYNCHRONIZE_CACHE
                        && matches!(rejected, Some(0x20 | 0x24));
                    if flush {
                        *self.last_flush.lock() = Some(match rejected {
                            Some(asc) if !try_16 => FlushOutcome::Rejected(op, asc),
                            _ => FlushOutcome::CheckCondition(sense),
                        });
                    }
                    let detail = match sense {
                        Ok(sense) => alloc::format!("{sense}"),
                        Err(error) => alloc::format!("REQUEST SENSE failed ({error:?})"),
                    };
                    println!(
                        "[USB-STORAGE] {:?} ctrl{} slot{} connection {}: SCSI {:#04x} CHECK CONDITION, {}, CDB={:02x?}",
                        self.host, self.controller, self.slot, self.connection, cdb[0], detail, cdb
                    );
                    if !probing && matches!(sense, Ok(Sense { codes: (0x06, _, _) | (0x02, 0x3a, _), .. }) | Err(_)) {
                        // Includes 06/28/00 (medium may have changed). If
                        // sense is unavailable, the old geometry is not safe
                        // either. The registration and discovery metadata
                        // share this flag.
                        self.quarantine();
                        return Err(FsError::IoError);
                    }
                    if mutating && matches!(sense, Ok(Sense { codes: (0x07, 0x27, _), deferred: false })) {
                        return Err(FsError::ReadOnly);
                    }
                    if let Some(asc) = rejected {
                        // `flush()` may retry this explicitly rejected command
                        // using the whole-LUN CACHE(16) equivalent.
                        return Err(FsError::UsbCacheRejected(asc));
                    }
                    if mutating || attempt >= MAX_ATTEMPTS || !matches!(sense, Ok(Sense { codes: (0x02 | 0x06, _, _), deferred: false })) {
                        return Err(FsError::IoError);
                    }
                    crate::timer::sleep_ms(50 * attempt as u64);
                }
                Err(error) => {
                    if flush { *self.last_flush.lock() = Some(FlushOutcome::Bot(error)); }
                    self.log_bot_error(cdb[0], error);
                    if !probing && matches!(error, BotError::Transport(UsbError::NoDevice)) {
                        self.quarantine();
                    }
                    if matches!(error, BotError::AfterCbw(UsbError::Busy | UsbError::NoMemory | UsbError::Unsupported)) {
                        self.quarantine();
                        return Err(FsError::IoError);
                    }
                    // A device can STALL a failed command's data stage. Our
                    // reset path cannot recover its CSW/sense, so a retry
                    // could silently consume a medium change or replay a write.
                    let ambiguous = !probing && !matches!(error,
                        BotError::Transport(UsbError::NoDevice | UsbError::Busy | UsbError::NoMemory | UsbError::Unsupported));
                    if ambiguous { self.quarantine(); }
                    if reset_done || attempt >= MAX_ATTEMPTS {
                        self.quarantine();
                        return Err(FsError::IoError);
                    }
                    if matches!(error,
                        BotError::Transport(UsbError::NoDevice | UsbError::Busy | UsbError::NoMemory | UsbError::Unsupported))
                    {
                        return Err(FsError::IoError);
                    }
                    reset_done = true;
                    if let Err(error) = super::resolve_stall(self.host, self.controller, self.slot, self.connection) {
                        self.quarantine();
                        println!("[USB-STORAGE] {:?} ctrl{} slot{}: BOT reset failed ({:?})",
                            self.host, self.controller, self.slot, error);
                        return Err(FsError::IoError);
                    }
                    // A transport error does not establish whether the write
                    // reached the medium. Recover BOT, not the failed write.
                    if ambiguous || mutating {
                        return Err(FsError::IoError);
                    }
                }
            }
        }
    }

    fn quarantine(&self) {
        if !self.media_valid.swap(false, Ordering::AcqRel) { return; }
        if self.sectors == 0 {
            // Discovery has not published a DiskInfo, so keep a tombstone
            // for this connection too. A rescan cannot safely send a CBW.
            FAILED_PROBES.lock().push(self.connection);
        }
        MEDIA_REFRESH.store(true, Ordering::Release);
        println!("[USB-STORAGE] connection {} quarantined; reconnect and remount", self.connection);
    }

    fn check_request(&self, sector: u64, bytes: usize) -> Result<u64, FsError> {
        if !self.media_valid.load(Ordering::Acquire) {
            return Err(FsError::IoError);
        }
        if bytes % SECTOR_SIZE != 0 {
            return Err(FsError::InvalidPath);
        }
        let count = u16::try_from(bytes / SECTOR_SIZE).map_err(|_| FsError::NotSupported)?;
        let start = sector;
        let end = sector.checked_add(u64::from(count)).ok_or(FsError::IoError)?;
        if self.sectors == 0 || end > self.sectors {
            return Err(FsError::IoError);
        }
        Ok(start)
    }

    // check_request validates the entire transfer before the first CBW.
    fn transfer_blocks(&mut self, lba: u64, chunk: &mut [u8], read: bool) -> Result<(), FsError> {
        let count = (chunk.len() / SECTOR_SIZE) as u16;
        if lba + u64::from(count) <= (1u64 << 32) {
            let cdb = read10_cdb(if read { 0x28 } else { 0x2a }, lba as u32, count);
            return self.execute(&cdb, Some(chunk), read);
        }
        let mut cdb = [0; 16];
        cdb[0] = if read { 0x88 } else { 0x8a };
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&u32::from(count).to_be_bytes());
        self.execute(&cdb, Some(chunk), read)
    }

    fn check_cache_rejection(&self) -> Result<(), FsError> {
        if !self.media_valid.load(Ordering::Acquire) { return Err(FsError::IoError); }
        match *self.last_flush.lock() {
            Some(FlushOutcome::Rejected(_, asc)) => Err(FsError::UsbCacheRejected(asc)),
            _ => Ok(()),
        }
    }

    fn log_bot_error(&self, opcode: u8, error: BotError) {
        println!("[USB-STORAGE] {:?} ctrl{} slot{}: BOT {:#04x} failed ({:?})",
            self.host, self.controller, self.slot, opcode, error);
    }

    fn request_sense(&mut self) -> Result<Sense, BotError> {
        let mut sense = [0u8; 18];
        match self.bot(&[0x03, 0, 0, 0, 18, 0], Some(&mut sense), true) {
            Ok(n) => parse_sense(&sense[..n]).ok_or(BotError::Protocol),
            Err(error) => {
                self.log_bot_error(0x03, error);
                if matches!(error, BotError::AfterCbw(UsbError::Busy | UsbError::NoMemory | UsbError::Unsupported)) {
                    self.quarantine();
                    return Err(error);
                }
                // Restore BOT synchronization if REQUEST SENSE itself broke its transport.
                if !matches!(error, BotError::CheckCondition | BotError::Transport(UsbError::NoDevice | UsbError::Busy | UsbError::NoMemory | UsbError::Unsupported)) {
                    if let Err(reset) = super::resolve_stall(self.host, self.controller, self.slot, self.connection) {
                        self.quarantine();
                        println!("[USB-STORAGE] {:?} ctrl{} slot{}: BOT reset after REQUEST SENSE failed ({reset:?})",
                            self.host, self.controller, self.slot);
                    }
                }
                Err(error)
            }
        }
    }

    /// Один цикл Bulk-Only Transport.
    fn bot(&mut self, cdb: &[u8], data: Option<&mut [u8]>, dir_in: bool) -> Result<usize, BotError> {
        let mut cbw = [0u8; 31];
        self.tag = self.tag.wrapping_add(1);

        let transfer_len = data.as_ref().map(|b| b.len()).unwrap_or(0) as u32;
        cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&transfer_len.to_le_bytes());
        cbw[12] = if dir_in { 0x80 } else { 0x00 };
        cbw[13] = 0; // LUN 0
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);

        // 1. Command stage
        let sent = super::bulk(self.host, self.controller, self.slot, self.connection, false, &mut cbw, BulkWait::Normal)?;
        if sent != cbw.len() {
            return Err(BotError::Protocol);
        }

        // 2. Data stage: consume the CSW even after a short IN.
        let transferred = if let Some(buffer) = data.filter(|buf| !buf.is_empty()) {
            super::bulk(self.host, self.controller, self.slot, self.connection, dir_in, buffer, BulkWait::Normal)
                .map_err(BotError::AfterCbw)?
        } else { 0 };

        // 3. Status stage
        let mut csw = [0u8; 13];
        let wait = match cdb[0] {
            SYNCHRONIZE_CACHE | SYNCHRONIZE_CACHE_16 => BulkWait::CacheStatus,
            _ => BulkWait::Normal,
        };
        let done = super::bulk(self.host, self.controller, self.slot, self.connection, true, &mut csw, wait)
            .map_err(BotError::AfterCbw)?;
        let csw = csw.get(..done).ok_or(BotError::Protocol)?;
        check_csw(csw, self.tag, transfer_len as usize, transferred, cdb[0] == 0x03)?;
        Ok(transferred)
    }
}

#[derive(Clone, Copy, Debug)]
enum BotError {
    Transport(UsbError),
    AfterCbw(UsbError),
    Protocol,
    CheckCondition,
}

#[derive(Clone, Copy, Debug)]
enum FlushOutcome {
    Complete(u8),
    Rejected(u8, u8),
    CheckCondition(Result<Sense, BotError>),
    Bot(BotError),
}

impl From<UsbError> for BotError {
    fn from(error: UsbError) -> Self { Self::Transport(error) }
}

fn check_csw(csw: &[u8], tag: u32, expected: usize, transferred: usize, allow_short: bool) -> Result<(), BotError> {
    if csw.len() != 13 || csw[..4] != CSW_SIGNATURE.to_le_bytes() || csw[4..8] != tag.to_le_bytes() {
        return Err(BotError::Protocol);
    }
    let residue = u32::from_le_bytes(csw[8..12].try_into().unwrap()) as usize;
    match csw[12] {
        1 if residue <= expected => Err(BotError::CheckCondition),
        0 if expected.checked_sub(residue) == Some(transferred) && (allow_short || residue == 0) => Ok(()),
        _ => Err(BotError::Protocol),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sense {
    codes: (u8, u8, u8),
    deferred: bool,
}

impl core::fmt::Display for Sense {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (key, asc, ascq) = self.codes;
        write!(f, "{key:02x}/{asc:02x}/{ascq:02x} (key/ASC/ASCQ){}", if self.deferred { " deferred" } else { "" })
    }
}

fn parse_sense(data: &[u8]) -> Option<Sense> {
    let response = data.first()? & 0x7f;
    let codes = match response {
        0x70 | 0x71 if data.len() >= 14 && data[7] >= 6 => (data[2] & 0x0f, data[12], data[13]),
        // A short BOT transfer is legal for REQUEST SENSE, but a truncated
        // descriptor response is not evidence that the cache CDB was rejected.
        0x72 | 0x73 if data.len() >= 8 && usize::from(data[7]) <= data.len() - 8 => {
            (data[1] & 0x0f, data[2], data[3])
        }
        _ => return None,
    };
    // Keep deferred sense in diagnostics, but never classify it as a
    // current CDB rejection (or current write protection).
    Some(Sense { codes, deferred: matches!(response, 0x71 | 0x73) })
}

impl From<UsbError> for FsError {
    fn from(_: UsbError) -> Self {
        FsError::IoError
    }
}

impl DiskIo for UsbDisk {
    fn is_unavailable_usb(&self) -> bool { !self.media_valid.load(Ordering::Acquire) }

    fn flush(&mut self) -> Result<(), FsError> {
        // LBA and count zero mean the whole LUN. In particular, a previous
        // WRITE(10) may have reached the device even if its cache sync failed.
        self.check_cache_rejection()?;
        if !self.cache_16.load(Ordering::Acquire) {
            match self.execute(&read10_cdb(SYNCHRONIZE_CACHE, 0, 0), None, false) {
                Err(FsError::UsbCacheRejected(0x20 | 0x24)) => self.cache_16.store(true, Ordering::Release),
                result => return result,
            }
        }
        let mut cdb = [0; 16];
        cdb[0] = SYNCHRONIZE_CACHE_16;
        self.execute(&cdb, None, false)
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let start = self.check_request(sector, buf.len())?;

        let mut done = 0usize;
        while done < buf.len() {
            let sectors = ((buf.len() - done) / SECTOR_SIZE).min(self.sectors_per_cmd);
            let lba = start + (done / SECTOR_SIZE) as u64;
            let chunk = &mut buf[done..done + sectors * SECTOR_SIZE];
            self.transfer_blocks(lba, chunk, true)?;
            done += sectors * SECTOR_SIZE;
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        let start = self.check_request(sector, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        self.check_cache_rejection()?;

        let mut done = 0usize;
        while done < buf.len() {
            let sectors = ((buf.len() - done) / SECTOR_SIZE).min(self.sectors_per_cmd);
            let lba = start + (done / SECTOR_SIZE) as u64;
            let mut chunk = buf[done..done + sectors * SECTOR_SIZE].to_vec();
            self.transfer_blocks(lba, &mut chunk, false)?;
            done += sectors * SECTOR_SIZE;
        }

        // Like AHCI/NVMe, report data-command completion here. Durability
        // belongs to flush(), which syncs the whole LUN. Some BOT devices
        // reject the optional LBA/range fields of SYNCHRONIZE CACHE(10).
        Ok(())
    }
}

fn cache_name(op: u8) -> &'static str {
    if op == SYNCHRONIZE_CACHE_16 { "SYNCHRONIZE CACHE(16)" } else { "SYNCHRONIZE CACHE(10)" }
}

/// CDB для READ(10)/WRITE(10)/SYNCHRONIZE CACHE(10) — раскладка одинаковая.
fn read10_cdb(opcode: u8, lba: u32, count: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = opcode;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&count.to_be_bytes());
    cdb
}

fn ascii_field(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &b in bytes {
        if b >= 0x20 && b < 0x7F {
            out.push(b as char);
        }
    }
    out
}

// ==========================================
// Реестр накопителей
// ==========================================

static DISKS: Mutex<Vec<DiskInfo>> = Mutex::new(Vec::new());
static FAILED_PROBES: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static MEDIA_REFRESH: AtomicBool = AtomicBool::new(false);

pub(super) fn take_media_refresh() -> bool {
    MEDIA_REFRESH.swap(false, Ordering::AcqRel)
}

/// A busy host cannot provide an authoritative disconnect snapshot.
pub fn refresh() -> Option<usize> {
    let devices = super::storage_devices()?;
    FAILED_PROBES.lock().retain(|id| devices.iter().any(|info| info.connection == *id));
    {
        let mut disks = DISKS.lock();
        disks.retain(|d| {
            let connected = devices.iter().any(|info| info.connection == d.connection);
            if !connected { d.media_valid.store(false, Ordering::Release); }
            connected
        });
    }
    Some(probe_devices(devices))
}

pub fn probe() -> usize {
    super::storage_devices().map_or(0, probe_devices)
}

fn probe_devices(devices: Vec<StorageInfo>) -> usize {
    if devices.is_empty() {
        return 0;
    }

    for info in devices {
        if FAILED_PROBES.lock().contains(&info.connection) || DISKS.lock()
            .iter()
            .any(|d| d.connection == info.connection)
        {
            continue;
        }
        match UsbDisk::discover(&info) {
            Ok((_, disk_info)) => {
                println!(
                    "[USB-STORAGE] {:?} ctrl{} slot{}: {} {} ({} sectors, {} MiB)",
                    info.host,
                    info.controller,
                    info.slot,
                    disk_info.model(),
                    disk_info.revision,
                    disk_info.sectors,
                    disk_info.size_mb()
                );
                DISKS.lock().push(disk_info);
            }
            Err(error) => println!(
                "[USB-STORAGE] {:?} ctrl{} slot{}: probe failed ({:?})",
                info.host, info.controller, info.slot, error
            ),
        }
    }
    DISKS.lock().iter().filter(|info| info.is_live()).count()
}

/// Список накопителей (для `diag usb`).
pub fn disks() -> Vec<DiskInfo> {
    // Quarantined entries remain as tombstones while the USB connection
    // exists. An explicit rescan cannot accidentally enable old handles.
    DISKS.lock().iter().filter(|info| info.is_live()).cloned().collect()
}

impl DiskInfo {
    pub(crate) fn is_live(&self) -> bool {
        self.media_valid.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(last_lba: u32, attention: Option<u8>) -> StorageInfo {
        use crate::drivers::usb::{BotModel, BOT};
        BOT.with(|state| {
            let mut model = BotModel::default();
            model.last_lba = last_lba;
            model.attention_on = attention;
            *state.borrow_mut() = Some(model);
        });
        StorageInfo { connection: 42, host: UsbHost::Xhci, controller: 0, slot: 1,
            port: 1, vendor: 0, product: 0, max_transfer: 512, speed: 3, max_burst: 0 }
    }

    #[test]
    fn probe_retries_attention_but_live_write_quarantines_every_open() {
        use crate::drivers::usb::BOT;
        let (mut live, info) = UsbDisk::new(&transport(127, Some(0))).unwrap();
        let mut stale = info.open();
        BOT.with(|state| state.borrow_mut().as_mut().unwrap().attention_on = Some(0x2a));
        assert!(live.write(2, &[42; 512]).is_err());
        assert!(!info.is_live());
        assert!(stale.is_unavailable_usb());
        assert!(stale.read(0, &mut [0; 512]).is_err());
        assert!(stale.write(0, &[1; 512]).is_err());
        assert!(take_media_refresh());
        BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
            [0, 3, 0, 0x12, 0x25, 0x2a, 3])); // no retransmit, no sync-cache
    }

    #[test]
    fn write_protection_is_reported_without_retry_or_quarantine() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(0x2a);
            model.sense = Some([7, 0x27, 0]);
        });
        assert!(matches!(disk.write(2, &[42; 512]), Err(FsError::ReadOnly)));
        assert!(info.is_live());
        BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
            [0, 0x12, 0x25, 0x2a, 3]));
    }

    #[test]
    fn device_that_rejects_ranged_sync_uses_only_whole_lun_flush() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| state.borrow_mut().as_mut().unwrap().reject_ranged_cache = true);
        disk.write(2, &[42; 2 * 512]).unwrap();
        // Simulate a second window asking for a barrier for the entire disk.
        info.open().flush().unwrap();
        BOT.with(|state| {
            let state = state.borrow();
            let model = state.as_ref().unwrap();
            assert_eq!(model.commands, [0, 0x12, 0x25, 0x2a, 0x2a, 0x35]);
            assert_eq!(model.cache_commands, [[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
        });
    }

    #[test]
    fn synchronize_cache_failure_is_not_reported_as_a_successful_flush() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        let fail_cache = |asc| BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(0x35);
            model.sense = Some([5, asc, 0]);
            model.reject_cache_16 = true;
            model.cache_16_sense = Some([5, asc, 0]);
        });
        fail_cache(0x24);
        assert!(disk.write(2, &[42; 512]).is_ok());
        assert!(matches!(disk.flush(), Err(FsError::UsbCacheRejected(0x24))));
        assert!(matches!(info.open().flush(), Err(FsError::UsbCacheRejected(0x24))));
        assert!(info.is_live());
        assert!(!disk.is_unavailable_usb());
        BOT.with(|state| {
            let state = state.borrow();
            let model = state.as_ref().unwrap();
            assert_eq!(model.commands, [0, 0x12, 0x25, 0x2a, 0x35, 3, 0x91, 3]);
            assert_eq!(model.cache_commands, [[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
        });
    }

    #[test]
    fn failed_mount_flush_keeps_check_condition_in_connection_diagnostics() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        assert_eq!(info.flush_status(), "not tested");
        BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(SYNCHRONIZE_CACHE);
            model.sense = Some([5, 0x24, 0]);
            model.deferred_sense = true;
        });
        assert!(matches!(info.open().flush(), Err(FsError::IoError)));
        assert_eq!(info.flush_status(), "CHECK CONDITION 05/24/00 (key/ASC/ASCQ) deferred");
        assert!(disk.read(0, &mut [0; 512]).is_ok());
        assert_eq!(info.flush_status(), "CHECK CONDITION 05/24/00 (key/ASC/ASCQ) deferred");
        assert!(disk.flush().is_ok());
        assert_eq!(info.flush_status(), "SYNCHRONIZE CACHE(10): OK");
        BOT.with(|state| state.borrow_mut().as_mut().unwrap().no_memory_stage = Some(0));
        assert!(disk.flush().is_err());
        assert_eq!(info.flush_status(), "BOT failed (Transport(NoMemory))");
    }

    #[test]
    fn rejected_whole_lun_flush_is_not_resent_across_windows_or_inherited_on_replug() {
        use crate::drivers::usb::BOT;
        for asc in [0x20, 0x24] {
            let (mut old, info) = UsbDisk::new(&transport(127, None)).unwrap();
            BOT.with(|state| {
                let mut state = state.borrow_mut();
                let model = state.as_mut().unwrap();
                model.attention_on = Some(SYNCHRONIZE_CACHE);
                model.reject_cache_16 = true;
                model.cache_16_sense = Some([5, asc, 0]);
                model.sense = Some([5, asc, 0]);
            });
            let error = info.open().flush().unwrap_err();
            assert_eq!(error, FsError::UsbCacheRejected(asc));
            assert!(info.flush_status().contains("barrier rejected, read-only until reconnect"));
            assert_eq!(error, old.flush().unwrap_err());
            assert_eq!(error, info.open().write(2, &[1; 512]).unwrap_err());
            assert!(info.open().read(2, &mut [0; 512]).is_ok());
            BOT.with(|state| {
                let state = state.borrow();
                let cmds = &state.as_ref().unwrap().commands;
                let tail = &[0x91, 3, 0x28][..];
                assert_eq!(&cmds[..5], [0, 0x12, 0x25, SYNCHRONIZE_CACHE, 3]);
                assert_eq!(&cmds[5..], tail);
            });

            // Same host, controller and slot, but no inherited cache policy.
            let mut replacement = transport(127, None);
            replacement.connection += 1;
            let (mut new, new_info) = UsbDisk::new(&replacement).unwrap();
            assert_eq!(new_info.flush_status(), "not tested");
            assert!(new.flush().is_ok());
            assert!(old.flush().is_err());
            BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
                [0, 0x12, 0x25, SYNCHRONIZE_CACHE]));
        }
    }

    #[test]
    fn unsupported_cache_10_uses_a_real_whole_lun_cache_16_barrier() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(SYNCHRONIZE_CACHE);
            model.sense = Some([5, 0x20, 0]);
            model.sense_reply = Some(vec![0x72, 5, 0x20, 0, 0, 0, 0, 0]);
        });
        disk.flush().unwrap();
        info.open().flush().unwrap();
        assert_eq!(info.flush_status(), "SYNCHRONIZE CACHE(16): OK");
        BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
            [0, 0x12, 0x25, 0x35, 3, 0x91, 0x91]));
        BOT.with(|state| state.borrow_mut().as_mut().unwrap().timeout_on_csw = Some(0x91));
        assert_eq!(disk.flush(), Err(FsError::IoError));
        assert!(!info.is_live());
        BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
            [0, 0x12, 0x25, 0x35, 3, 0x91, 0x91, 0x91]));
    }

    #[test]
    fn invalid_field_cache_10_uses_only_a_successful_whole_lun_cache_16_barrier() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(SYNCHRONIZE_CACHE);
            model.reject_cache_10 = true;
            model.sense = Some([5, 0x24, 0]);
        });

        assert!(disk.flush().is_ok());
        assert!(info.is_live());
        assert_eq!(info.flush_status(), "SYNCHRONIZE CACHE(16): OK");
        BOT.with(|state| {
            let state = state.borrow();
            let model = state.as_ref().unwrap();
            assert_eq!(model.commands, [0, 0x12, 0x25, SYNCHRONIZE_CACHE, 3, SYNCHRONIZE_CACHE_16]);
            assert_eq!(model.cache_commands, [[SYNCHRONIZE_CACHE, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
        });
    }

    #[test]
    fn cache_16_rejection_after_cache_10_invalid_field_remains_a_failure() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| {
            let mut state = state.borrow_mut();
            let model = state.as_mut().unwrap();
            model.attention_on = Some(SYNCHRONIZE_CACHE);
            model.reject_cache_10 = true;
            model.reject_cache_16 = true;
            model.sense = Some([5, 0x24, 0]);
        });

        assert_eq!(disk.flush(), Err(FsError::UsbCacheRejected(0x20)));
        assert!(info.is_live());
        assert!(info.flush_status().contains("barrier rejected, read-only until reconnect"));
        BOT.with(|state| assert_eq!(
            state.borrow().as_ref().unwrap().commands,
            [0, 0x12, 0x25, SYNCHRONIZE_CACHE, 3, SYNCHRONIZE_CACHE_16, 3]
        ));
    }

    #[test]
    fn truncated_descriptor_sense_does_not_authorize_cache_16() {
        use crate::drivers::usb::BOT;
        for reply in [vec![0x72, 5, 0x20, 0], vec![0x72, 5, 0x20, 0, 0, 0, 0, 1]] {
            let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
            BOT.with(|state| {
                let mut state = state.borrow_mut();
                let model = state.as_mut().unwrap();
                model.attention_on = Some(SYNCHRONIZE_CACHE);
                model.sense_reply = Some(reply);
            });
            assert_eq!(disk.flush(), Err(FsError::IoError));
            assert_eq!(info.flush_status(), "CHECK CONDITION; REQUEST SENSE failed (Protocol)");
            assert!(!info.is_live());
            BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands,
                [0, 0x12, 0x25, SYNCHRONIZE_CACHE, 3]));
        }
    }

    #[test]
    fn failed_bot_reset_during_discovery_prevents_reprobe_of_same_connection() {
        use crate::drivers::usb::BOT;
        for (connection, opcode) in [(91, 0x25), (92, 0x03)] {
            let mut device = transport(127, (opcode == 0x03).then_some(0));
            device.connection = connection;
            BOT.with(|state| {
                let mut state = state.borrow_mut();
                let model = state.as_mut().unwrap();
                model.timeout_on_csw = Some(opcode);
                model.fail_reset = true;
            });
            assert!(UsbDisk::new(&device).is_err());
            assert!(FAILED_PROBES.lock().contains(&connection));
            FAILED_PROBES.lock().retain(|id| *id != connection);
            BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().resets, 1));
        }
    }

    #[test]
    fn cache_csw_timeout_resets_bot_without_request_sense_or_replaying_flush() {
        use crate::drivers::usb::BOT;
        let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
        BOT.with(|state| state.borrow_mut().as_mut().unwrap().timeout_on_csw = Some(SYNCHRONIZE_CACHE));
        assert!(matches!(disk.flush(), Err(FsError::IoError)));
        assert_eq!(info.flush_status(), "BOT failed (AfterCbw(Timeout))");
        assert!(!info.is_live());
        assert!(disk.is_unavailable_usb());
        assert!(matches!(info.open().read(0, &mut [0; 512]), Err(FsError::IoError)));
        BOT.with(|state| {
            let state = state.borrow();
            let model = state.as_ref().unwrap();
            assert_eq!(model.commands, [0, 0x12, 0x25, SYNCHRONIZE_CACHE]);
            assert_eq!(model.resets, 1);
        });
    }

    #[test]
    fn no_memory_quarantines_only_after_cbw() {
        use crate::drivers::usb::BOT;
        for stage in 0..=2 {
            let (mut disk, info) = UsbDisk::new(&transport(127, None)).unwrap();
            BOT.with(|state| state.borrow_mut().as_mut().unwrap().no_memory_stage = Some(stage));
            assert!(disk.write(2, &[42; 512]).is_err());
            assert_eq!(info.is_live(), stage == 0);
            assert_eq!(info.open().read(0, &mut [0; 512]).is_ok(), stage == 0);
            BOT.with(|state| {
                let state = state.borrow();
                assert_eq!(state.as_ref().unwrap().commands, [0, 0x12, 0x25, if stage == 0 { 0x28 } else { 0x2a }]);
            });
        }
    }

    #[test]
    fn capacity16_checks_geometry_and_never_wraps_io() {
        use crate::drivers::usb::BOT;
        let high = 1u64 << 32;
        for geometry in [(high, 4096), (123, 512), (u64::MAX, 512), (u64::MAX / 512, 512)] {
            let device = transport(u32::MAX, None);
            BOT.with(|s| s.borrow_mut().as_mut().unwrap().capacity16 = Some(geometry));
            assert!(UsbDisk::new(&device).is_err());
        }
        let mut device = transport(u32::MAX, None);
        device.max_transfer = 1024;
        BOT.with(|s| s.borrow_mut().as_mut().unwrap().capacity16 = Some((high + 1, 512)));
        let (mut disk, info) = UsbDisk::new(&device).unwrap();
        assert_eq!(info.sectors, high + 2);
        assert!(disk.read(high + 1, &mut [0; 1024]).is_err());
        assert!(disk.write(u64::MAX, &[0; 512]).is_err());
        disk.read(high - 1, &mut [0; 1024]).unwrap();
        disk.write(high + 1, &[1; 512]).unwrap();
        BOT.with(|s| {
            let model = s.borrow();
            let model = model.as_ref().unwrap();
            assert_eq!(model.commands, [0, 0x12, 0x25, 0x9e, 0x88, 0x8a]);
            assert_eq!(model.wide_io, [(0x88, high - 1, 2), (0x8a, high + 1, 1)]);
        });
    }

    #[test]
    fn capacity_sentinel_and_entire_request_checked_before_cbw() {
        use crate::drivers::usb::BOT;
        assert!(matches!(UsbDisk::new(&transport(u32::MAX, None)), Err(FsError::NotSupported)));
        let (mut disk, info) = UsbDisk::new(&transport(u32::MAX - 1, None)).unwrap();
        let last = u64::from(u32::MAX - 1);
        assert_eq!(info.sectors, last + 1);
        assert_eq!(disk.check_request(last - 65534, 65535 * 512).unwrap(), last - 65534);
        assert!(disk.check_request(0, 65536 * 512).is_err());
        assert!(disk.write(last, &[1; 1024]).is_err());
        assert!(disk.read(last, &mut [0; 1024]).is_err());
        assert!(disk.read(1 << 32, &mut [0; 512]).is_err());
        assert!(disk.write(u64::MAX, &[1; 512]).is_err());
        BOT.with(|state| assert_eq!(state.borrow().as_ref().unwrap().commands, [0, 0x12, 0x25]));
        assert!(disk.read(last, &mut [0; 512]).is_ok());
        assert_eq!(&read10_cdb(0x28, last as u32, 1)[2..6], &[0xff, 0xff, 0xff, 0xfe]);
    }

    #[test]
    fn csw_distinguishes_scsi_failure_from_phase_error() {
        let mut csw = [0u8; 13];
        csw[..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
        csw[4..8].copy_from_slice(&42u32.to_le_bytes());
        csw[8..12].copy_from_slice(&512u32.to_le_bytes());
        csw[12] = 1;
        assert!(matches!(check_csw(&csw, 42, 512, 0, false), Err(BotError::CheckCondition)));
        assert!(matches!(check_csw(&csw, 41, 512, 0, false), Err(BotError::Protocol)));
        csw[12] = 2;
        assert!(matches!(check_csw(&csw, 42, 512, 0, false), Err(BotError::Protocol)));
        csw[12] = 0;
        csw[8..12].copy_from_slice(&10u32.to_le_bytes());
        assert!(check_csw(&csw, 42, 18, 8, false).is_err());
        assert!(check_csw(&csw, 42, 18, 8, true).is_ok());
    }

    #[test]
    fn sense_preserves_key_asc_and_ascq_in_both_formats() {
        let mut fixed = [0u8; 18];
        fixed[0] = 0xf0;
        fixed[2] = 0x86;
        fixed[7] = 10;
        fixed[12..14].copy_from_slice(&[0x29, 1]);
        assert_eq!(parse_sense(&fixed), Some(Sense { codes: (6, 0x29, 1), deferred: false }));
        assert_eq!(parse_sense(&[0x72, 2, 4, 1, 0, 0, 0, 0]), Some(Sense { codes: (2, 4, 1), deferred: false }));
        assert_eq!(parse_sense(&[0x73, 5, 0x24, 0, 0, 0, 0, 0]), Some(Sense { codes: (5, 0x24, 0), deferred: true }));
        assert_eq!(parse_sense(&fixed[..13]), None);
        assert_eq!(parse_sense(&[0x74, 2, 4, 1]), None);
    }
}
