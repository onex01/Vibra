// Блочный ввод-вывод и совместный доступ к диску из нескольких окон.

use super::slot::IoSlot;
use super::vfs::FsError;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

/// Счётчики блочного I/O для `top`/`df`: сколько байт реально прошло через
/// VFS. Считаются в `CountingDisk`, то есть на уровне менеджера дисков.
static DISK_READ_BYTES: AtomicU64 = AtomicU64::new(0);
static DISK_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn io_stats() -> (u64, u64) {
    (
        DISK_READ_BYTES.load(Ordering::Relaxed),
        DISK_WRITE_BYTES.load(Ordering::Relaxed),
    )
}

use super::volume_lease::{self, Lease, LeaseTable, Outcome, Registration, Request, Scope};
use spin::Mutex;

pub(super) type Registry = Arc<Mutex<LeaseTable>>;

impl From<volume_lease::Error> for FsError {
    fn from(error: volume_lease::Error) -> Self {
        use volume_lease::Error::*;
        match error {
            Busy | Conflict | AlreadyRegistered => Self::Busy,
            ReadOnly => Self::ReadOnly,
            InvalidCapacity | InvalidWindow | InvalidLength => Self::InvalidPath,
            IdExhausted => Self::ResourceLimit,
            _ => Self::IoError,
        }
    }
}

/// One transport per registration. A clone grants no I/O authority.
#[derive(Clone)]
pub struct SharedDisk(Arc<RegisteredDisk>);

struct RegisteredDisk {
    table: Registry,
    registration: Registration,
    device: IoSlot<Box<dyn DiskIo>>,
    sector_size: usize,
    read_only: bool,
    usb: bool,
}

impl Drop for RegisteredDisk {
    fn drop(&mut self) {
        let _ = self.table.lock().revoke(&self.registration);
    }
}

impl SharedDisk {
    pub(super) fn register(table: Registry, slot: u64, sectors: u64, usb: bool,
        device: Box<dyn DiskIo>) -> Result<Self, FsError> {
        let sector_size = device.sector_size();
        if !matches!(sector_size, 512 | 2048 | 4096) || sectors > u64::MAX / 512
            || sectors % (sector_size / 512) as u64 != 0 {
            return Err(FsError::InvalidPath);
        }
        let read_only = device.is_read_only();
        let registration = table.lock().register_unverified(slot, sectors, !read_only)?;
        Ok(Self(Arc::new(RegisteredDisk {
            table, registration, device: IoSlot::new(device), sector_size, read_only, usb,
        })))
    }

    pub fn same_device(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub fn id(&self) -> usize { Arc::as_ptr(&self.0) as usize }
    pub fn sector_size(&self) -> usize { self.0.sector_size }
    pub fn is_read_only(&self) -> bool { self.0.read_only }

    pub(super) fn revoke(&self) {
        let _ = self.0.table.lock().revoke(&self.0.registration);
    }

    fn unavailable_usb(&self) -> bool {
        if !self.0.usb { return false; }
        if self.0.table.lock().check_registration(&self.0.registration).is_err() { return true; }
        self.0.device.with(|disk| Ok(disk.is_unavailable_usb())).unwrap_or(false)
    }

    pub(super) fn open(&self, scope: Scope) -> Result<WindowDisk, FsError> {
        let (start, sectors, writable) = match scope {
            Scope::ReadOnly { start, sectors } => (start, sectors, false),
            Scope::ReadWrite { start, sectors } | Scope::Format { start, sectors } => (start, sectors, true),
        };
        // An ambiguous RMW must not share a physical block with another volume.
        let ratio = (self.sector_size() / SECTOR_SIZE) as u64;
        if writable && (start % ratio != 0 || sectors % ratio != 0) {
            return Err(FsError::InvalidPath);
        }
        let lease = self.0.table.lock().acquire(&self.0.registration, scope)?;
        Ok(WindowDisk { disk: self.clone(), lease: Some(lease), start, sectors, writable })
    }

    pub(crate) fn open_ro(&self, start: u64, sectors: u64) -> Result<WindowDisk, FsError> {
        self.open(Scope::ReadOnly { start, sectors })
    }

    pub(crate) fn open_rw(&self, start: u64, sectors: u64) -> Result<WindowDisk, FsError> {
        self.open(Scope::ReadWrite { start, sectors })
    }
}

pub struct WindowDisk {
    disk: SharedDisk,
    lease: Option<Lease>,
    start: u64,
    sectors: u64,
    writable: bool,
}

impl WindowDisk {
    fn run(&self, request: Request, io: impl FnOnce(&mut dyn DiskIo, Option<u64>) -> Result<(), FsError>) -> Result<(), FsError> {
        let lease = self.lease.as_ref().ok_or(FsError::IoError)?;
        let disk = &self.disk.0;
        let ticket = disk.table.lock().begin(lease, request)?;
        let mut submitted = false;
        let mut unavailable = false;
        let result = disk.device.with(|device| {
            if device.is_unavailable_usb() {
                unavailable = true;
                return Err(FsError::IoError);
            }
            submitted = true;
            let result = io(device.as_mut(), ticket.disk_sector());
            unavailable = device.is_unavailable_usb();
            result
        });
        let mut table = disk.table.lock();
        if unavailable {
            // A read can also discover loss of attachment. Revoke before
            // returning the ticket; this retains any unflushed write state.
            let _ = table.revoke(&disk.registration);
        }
        let finish = if result.is_ok() {
            table.finish_success(ticket)
        } else {
            let outcome = match (submitted, request, &result) {
                (false, _, _) | (_, Request::Read { .. }, _) => Outcome::Known,
                (true, _, Err(FsError::UsbCacheRejected(_))) if disk.usb => {
                    Outcome::CacheBarrierRejected
                }
                _ => Outcome::UnknownWrite,
            };
            table.finish(ticket, outcome)
        };
        // Preserve the backend error (notably explicit USB cache rejection).
        result.and_then(|_| finish.map_err(Into::into))
    }
}

impl Drop for WindowDisk {
    fn drop(&mut self) { let _ = self.close(); }
}

impl DiskIo for WindowDisk {
    fn volume_id(&self) -> Option<(usize, u64)> { Some((self.disk.id(), self.start)) }
    fn sectors_512(&self) -> Option<u64> { Some(self.sectors) }
    fn sector_size(&self) -> usize { self.disk.sector_size() }
    fn is_read_only(&self) -> bool { !self.writable }
    fn is_unavailable_usb(&self) -> bool { self.disk.unavailable_usb() }
    fn close(&mut self) -> Result<(), FsError> {
        if let Some(lease) = &self.lease {
            self.disk.0.table.lock().release(lease)?;
            self.lease = None;
        }
        Ok(())
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.run(Request::Read { sector, bytes: buf.len() }, |disk, absolute| disk.read(absolute.unwrap(), buf))
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        self.run(Request::Write { sector, bytes: buf.len() }, |disk, absolute| disk.write(absolute.unwrap(), buf))
    }
    fn flush(&mut self) -> Result<(), FsError> {
        self.run(Request::Flush, |disk, _| disk.flush())
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let sector = lba.checked_mul((self.sector_size() / SECTOR_SIZE) as u64).ok_or(FsError::IoError)?;
        self.read(sector, buf)
    }
}

/// Прозрачная обёртка, которая считает прочитанные/записанные байты.
pub struct CountingDisk {
    inner: Box<dyn DiskIo>,
}

impl CountingDisk {
    pub fn new(inner: Box<dyn DiskIo>) -> Self {
        Self { inner }
    }
}

impl DiskIo for CountingDisk {
    fn flush(&mut self) -> Result<(), FsError> { self.inner.flush() }
    fn close(&mut self) -> Result<(), FsError> { self.inner.close() }
    fn sectors_512(&self) -> Option<u64> { self.inner.sectors_512() }
    fn is_unavailable_usb(&self) -> bool { self.inner.is_unavailable_usb() }
    fn volume_id(&self) -> Option<(usize, u64)> {
        self.inner.volume_id()
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let result = self.inner.read(sector, buf);
        if result.is_ok() {
            DISK_READ_BYTES.fetch_add(buf.len() as u64, Ordering::Relaxed);
        }
        result
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        let result = self.inner.write(sector, buf);
        if result.is_ok() {
            DISK_WRITE_BYTES.fetch_add(buf.len() as u64, Ordering::Relaxed);
        }
        result
    }

    fn sector_size(&self) -> usize {
        self.inner.sector_size()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let result = self.inner.read_lba(lba, buf);
        if result.is_ok() {
            DISK_READ_BYTES.fetch_add(buf.len() as u64, Ordering::Relaxed);
        }
        result
    }
}

/// Базовая единица адресации block layer: все `DiskIo::read(sector)` считают
/// `sector` в 512-байтных единицах, даже если устройство 4Kn.
pub const SECTOR_SIZE: usize = 512;

/// Трейт для дискового ввода-вывода
pub trait DiskIo: Send + Sync {
    /// Invalidate the window for all users. The owner must flush first.
    fn close(&mut self) -> Result<(), FsError> { Ok(()) }
    fn sectors_512(&self) -> Option<u64> { None }
    /// Make previous successful writes durable before publishing dependent metadata.
    /// `UsbCacheRejected` proves explicit rejection of the USB barrier, but
    /// does not make any prior writes durable.
    fn flush(&mut self) -> Result<(), FsError> { Err(FsError::NotSupported) }
    /// Non-I/O check: a disconnected or quarantined USB registration cannot be used again.
    fn is_unavailable_usb(&self) -> bool { false }
    /// Только на время жизни окна. Один Arc устройства + начало в секторах по 512 Б.
    fn volume_id(&self) -> Option<(usize, u64)> { None }

    /// Чтение сектора
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError>;
    /// Запись сектора (опционально). Для долговечности вызывающий использует
    /// `flush`. Ошибка записи сама по себе не гарантирует неизменность диска.
    /// `UsbCacheRejected` is reserved for a USB write blocked before any data
    /// command was sent because the barrier had already been rejected.
    fn write(&mut self, _sector: u64, _buf: &[u8]) -> Result<(), FsError> {
        // По умолчанию - только чтение
        Err(FsError::ReadOnly)
    }

    /// Устройство только для чтения (CD/DVD, ISO-образ).
    fn is_read_only(&self) -> bool {
        false
    }

    /// Размер логического сектора устройства (512 или 4096).
    ///
    /// FS-слой исторически считает сектора 512-байтными; это значение нужно
    /// для GPT/разделов на 4Kn-дисках.
    fn sector_size(&self) -> usize {
        512
    }

    /// Прочитать один логический сектор устройства по LBA.
    ///
    /// В отличие от `read`, номер `lba` — это номер сектора устройства
    /// (512 или 4096 байт), а не байтовое смещение/512. Нужен для GPT на 4Kn.
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.read(lba, buf)
    }
}
