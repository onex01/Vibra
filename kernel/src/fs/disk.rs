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

/// Один экземпляр на регистрацию устройства. Клоны ссылаются на тот же
/// драйвер. Геометрия относится к этой регистрации и доступна даже при I/O.
#[derive(Clone)]
pub struct SharedDisk {
    device: Arc<IoSlot<Box<dyn DiskIo>>>,
    sector_size: usize,
    read_only: bool,
}

impl SharedDisk {
    pub fn new(device: Box<dyn DiskIo>) -> Self {
        Self {
            sector_size: device.sector_size(),
            read_only: device.is_read_only(),
            device: Arc::new(IoSlot::new(device)),
        }
    }

    pub fn same_device(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.device, &other.device)
    }

    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.device) as usize
    }
}

impl DiskIo for SharedDisk {
    fn volume_id(&self) -> Option<(usize, u64)> { Some((self.id(), 0)) }
    fn sector_size(&self) -> usize { self.sector_size }
    fn is_read_only(&self) -> bool { self.read_only }
    fn is_unavailable_usb(&self) -> bool {
        self.device.with(|disk| Ok(disk.is_unavailable_usb())).unwrap_or(false)
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.device.with(|disk| disk.read(sector, buf))
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        if self.read_only { return Err(FsError::ReadOnly); }
        self.device.with(|disk| disk.write(sector, buf))
    }

    fn flush(&mut self) -> Result<(), FsError> {
        self.device.with(|disk| disk.flush())
    }

    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.device.with(|disk| disk.read_lba(lba, buf))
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
    /// Make previous successful writes durable before publishing dependent metadata.
    fn flush(&mut self) -> Result<(), FsError> { Err(FsError::NotSupported) }
    /// Non-I/O check: a disconnected or quarantined USB registration cannot be used again.
    fn is_unavailable_usb(&self) -> bool { false }
    /// Только на время жизни окна. Один Arc устройства + начало в секторах по 512 Б.
    fn volume_id(&self) -> Option<(usize, u64)> { None }

    /// Чтение сектора
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError>;
    /// Запись сектора (опционально). Для долговечности вызывающий использует
    /// `flush`. Ошибка записи сама по себе не гарантирует неизменность диска.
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
