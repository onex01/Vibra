// VFS — Virtual File System для Vibra Kernel
//
// Единый интерфейс для всех файловых систем.
// Поддерживает: права доступа, ownership, symbolic links (планируется).

use alloc::string::String;
use alloc::vec::Vec;
use alloc::boxed::Box;
use core::fmt;
use super::mount::MountTable;

/// Ошибки файловой системы
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FsError {
    NotFound,
    PermissionDenied,
    IoError,
    CrossLink(u32),
    InvalidPath,
    AlreadyExists,
    NotEmpty,
    NotADirectory,
    IsADirectory,
    DiskFull,
    ReadOnly,
    ReservedLogVolume,
    WriteBarrierFailed,
    UsbCacheRejected(u8),
    NotSupported,
    Busy,
    SameFile,
    Cancelled,
    CleanupFailed,
    StagedCleanupFailed,
    ResourceLimit,
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsError::NotFound => write!(f, "File or directory not found"),
            FsError::PermissionDenied => write!(f, "Permission denied"),
            FsError::IoError => write!(f, "I/O error"),
            FsError::CrossLink(cluster) => write!(f, "Multiple owners or a cycle at cluster {cluster}"),
            FsError::InvalidPath => write!(f, "Invalid path"),
            FsError::AlreadyExists => write!(f, "File already exists"),
            FsError::NotEmpty => write!(f, "Directory not empty"),
            FsError::NotADirectory => write!(f, "Not a directory"),
            FsError::IsADirectory => write!(f, "Is a directory"),
            FsError::DiskFull => write!(f, "Disk full"),
            FsError::ReadOnly => write!(f, "Read-only file system"),
            FsError::ReservedLogVolume => write!(f, "Read-only file system (VIBRALOG is reserved for the log writer)"),
            FsError::WriteBarrierFailed => write!(f, "Write barrier failed (I/O error)"),
            FsError::UsbCacheRejected(asc) => write!(f, "USB write barrier rejected: SYNCHRONIZE CACHE sense 05/{asc:02x}/00; use read-only"),
            FsError::NotSupported => write!(f, "Operation not supported"),
            FsError::Busy => write!(f, "Resource busy"),
            FsError::SameFile => write!(f, "Source and destination are the same file"),
            FsError::Cancelled => write!(f, "Operation cancelled"),
            FsError::CleanupFailed => write!(f, "Directory updated, failed to reclaim old clusters"),
            FsError::StagedCleanupFailed => write!(f, "Could not reclaim unpublished clusters"),
            FsError::ResourceLimit => write!(f, "Filesystem traversal memory limit reached"),
        }
    }
}

/// Тип файлового объекта
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FileType {
    File,
    Directory,
    Symlink,
    Device,
}

/// Права доступа (rwxrwxrwx)
#[derive(Debug, Clone, Copy)]
pub struct Permissions {
    pub owner_read: bool,
    pub owner_write: bool,
    pub owner_exec: bool,
    pub group_read: bool,
    pub group_write: bool,
    pub group_exec: bool,
    pub other_read: bool,
    pub other_write: bool,
    pub other_exec: bool,
}

impl Permissions {
    pub fn new(rwx: u16) -> Self {
        Self {
            owner_read: (rwx & 0o400) != 0,
            owner_write: (rwx & 0o200) != 0,
            owner_exec: (rwx & 0o100) != 0,
            group_read: (rwx & 0o040) != 0,
            group_write: (rwx & 0o020) != 0,
            group_exec: (rwx & 0o010) != 0,
            other_read: (rwx & 0o004) != 0,
            other_write: (rwx & 0o002) != 0,
            other_exec: (rwx & 0o001) != 0,
        }
    }

    pub fn to_octal(&self) -> u16 {
        let mut mode = 0u16;
        if self.owner_read { mode |= 0o400; }
        if self.owner_write { mode |= 0o200; }
        if self.owner_exec { mode |= 0o100; }
        if self.group_read { mode |= 0o040; }
        if self.group_write { mode |= 0o020; }
        if self.group_exec { mode |= 0o010; }
        if self.other_read { mode |= 0o004; }
        if self.other_write { mode |= 0o002; }
        if self.other_exec { mode |= 0o001; }
        mode
    }

    pub fn to_string(&self) -> String {
        let mut s = String::new();
        s.push(if self.owner_read { 'r' } else { '-' });
        s.push(if self.owner_write { 'w' } else { '-' });
        s.push(if self.owner_exec { 'x' } else { '-' });
        s.push(if self.group_read { 'r' } else { '-' });
        s.push(if self.group_write { 'w' } else { '-' });
        s.push(if self.group_exec { 'x' } else { '-' });
        s.push(if self.other_read { 'r' } else { '-' });
        s.push(if self.other_write { 'w' } else { '-' });
        s.push(if self.other_exec { 'x' } else { '-' });
        s
    }
}

/// Метаданные файла
#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub name: String,
    pub file_type: FileType,
    pub size: usize,
    pub permissions: Permissions,
    pub uid: u32,
    pub gid: u32,
    pub created: u64,
    pub modified: u64,
}

/// Запись в директории
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub file_type: FileType,
    pub size: usize,
    pub permissions: Permissions,
    pub uid: u32,
    pub gid: u32,
}

/// Позиция для seek
#[derive(Debug, Clone, Copy)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

/// Трейт для файлового объекта
pub trait File: Send + Sync {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError>;
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError>;
    fn position(&self) -> u64;
    fn size(&self) -> usize;
    fn close(self: Box<Self>) -> Result<(), FsError> { Ok(()) }
}

/// Запись вне каталога. До успешного commit исходная запись остаётся на месте.
pub trait PendingWrite {
    fn write(&mut self, data: &[u8]) -> Result<usize, FsError>;
    fn commit(self: Box<Self>) -> Result<(), FsError>;
    fn abort(self: Box<Self>) -> Result<(), FsError>;
    fn commit_transfer(self: Box<Self>) -> Result<(), CommitError> {
        self.commit().map_err(|error| CommitError::new(error, "publishing destination"))
    }
}

#[derive(Debug)]
pub struct CommitError {
    pub error: FsError,
    pub phase: &'static str,
    pub cleanup: Option<FsError>,
}

impl CommitError {
    pub(super) fn new(error: FsError, phase: &'static str) -> Self {
        Self { error, phase, cleanup: None }
    }
}

/// Allocation units from the on-disk allocation table. Orphans require a tree walk.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AllocationReport {
    pub unit_bytes: u32,
    pub total: u32,
    pub free: u32,
    pub bad: u32,
    pub orphans: Option<u32>,
    pub free_hint: Option<u32>,
}

/// Трейт для файловой системы
pub trait FileSystem: Send + Sync {
    /// Preflight sibling names before merging into an existing directory.
    fn check_merge_names(&self, _dir: &str, _entries: &[DirEntry]) -> Result<(), FsError> { Ok(()) }
    fn name(&self) -> &str;
    fn allocation_report(&self, _check_owners: bool) -> Result<AllocationReport, FsError> {
        Err(FsError::NotSupported)
    }
    fn mount(&mut self) -> Result<(), FsError>;
    fn unmount(&mut self) -> Result<(), FsError>;
    fn is_unavailable_usb(&self) -> bool { false }
    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError>;
    /// Только создание нового файла. Существующее имя никогда не усекается.
    fn create(&mut self, path: &str) -> Result<Box<dyn File>, FsError>;
    fn stage(&self, _path: &str, _replace: bool) -> Result<Box<dyn PendingWrite>, FsError> {
        Err(FsError::NotSupported)
    }
    fn rename(&mut self, _source: &str, _dest: &str) -> Result<(), FsError> {
        Err(FsError::NotSupported)
    }
    fn touch(&mut self, _path: &str) -> Result<(), FsError> {
        Err(FsError::NotSupported)
    }
    /// Persistent FAT32 serial from the extended BPB, independent of the device registration.
    fn fat_serial(&self) -> Option<u32> { None }
    /// Идентичность одного тома при нескольких монтированиях в этой загрузке.
    fn volume_id(&self) -> Option<(usize, u64)> { None }
    fn same_file(&self, source: &str, dest: &str) -> Result<bool, FsError> {
        Ok(source == dest)
    }
    /// Check known restrictions before a staged move writes anything to its destination.
    fn check_move_source(&self, _path: &str) -> Result<(), FsError> { Ok(()) }
    /// Check ownership once, before publishing the first entry of a move.
    fn check_move_volume(&self) -> Result<(), FsError> { Ok(()) }
    fn remove(&mut self, path: &str) -> Result<(), FsError>;
    fn mkdir(&mut self, path: &str) -> Result<(), FsError>;
    fn rmdir(&mut self, path: &str) -> Result<(), FsError>;
    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError>;
    fn exists(&self, path: &str) -> bool;
    fn stat(&self, path: &str) -> Result<FileMetadata, FsError>;
    /// Записать отложенные метаданные на носитель.
    ///
    /// По умолчанию — no-op: FAT32 пишет инкрементально, а read-only ФС
    /// ничего не откладывают. Нужен для `sync`/`umount`.
    fn sync(&mut self, _path: &str) -> Result<(), FsError> { Ok(()) }
    fn chmod(&mut self, _path: &str, _mode: u16) -> Result<(), FsError> { Err(FsError::NotSupported) }
    fn chown(&mut self, _path: &str, _uid: u32, _gid: u32) -> Result<(), FsError> { Err(FsError::NotSupported) }
}

/// Pin the mount until close or drop, including while inner.close performs I/O.
pub(super) struct MountedFile {
    pub inner: Box<dyn File>,
    pub readonly: bool,
    pub _mount: super::mount::FsHandle,
}

impl File for MountedFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.read(buf)
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError> {
        if self.readonly { return Err(FsError::ReadOnly); }
        self.inner.write(buf)
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError> {
        self.inner.seek(pos)
    }

    fn position(&self) -> u64 {
        self.inner.position()
    }

    fn size(&self) -> usize {
        self.inner.size()
    }

    fn close(self: Box<Self>) -> Result<(), FsError> {
        self.inner.close()
    }
}

/// Менеджер виртуальной файловой системы
pub struct VfsManager {
    pub mount_table: spin::Mutex<MountTable>,
}

impl VfsManager {
    pub fn new() -> Self {
        VfsManager {
            mount_table: spin::Mutex::new(MountTable::new()),
        }
    }
    
    pub fn mount(&self, path: &str, fs: Box<dyn FileSystem>, readonly: bool) -> Result<(), FsError> {
        self.mount_table.lock().mount(path, fs, readonly)
    }

    /// Найти ФС для пути и вернуть (индекс, относительный путь)
    pub fn resolve(&self, path: &str) -> Option<(usize, String)> {
        self.mount_table.lock().find_fs(path)
    }
}
