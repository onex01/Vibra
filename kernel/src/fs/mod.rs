pub(crate) mod slot;
mod operations;
pub(crate) mod settings;
pub(crate) mod install;
pub use operations::*;
mod transfer;
#[cfg_attr(not(test), allow(dead_code))] // No production backend uses the contract yet.
pub(crate) mod write_contract;
mod volume_lease;
pub use transfer::*;
pub mod vfs;
pub mod mount;
pub mod ramfs;
pub mod fat32;
mod fat_timestamp;
pub mod ext2;
pub mod vibrafs;
pub mod ntfs;
pub mod exfat;
mod btrfs;
pub mod iso9660;
pub mod disk;
pub mod partition;
#[cfg(not(test))]
pub mod blockdev;
pub mod disk_manager;
mod disk_probe;
#[cfg(not(test))]
pub mod procfs;
#[cfg(not(test))]
pub mod sysfs;
pub mod devtmpfs;

pub use vfs::*;
pub use ramfs::RamFs;
pub use fat32::Fat32Fs;
pub use ext2::Ext2Fs;
pub use ntfs::NtfsFs;
pub use exfat::ExfatFs;
pub use iso9660::IsoFs;
pub use disk::DiskIo;
pub use disk_manager::DiskManager;

use spin::{Lazy, Mutex};
use alloc::string::String;
use alloc::vec::Vec;
use alloc::boxed::Box;

/// Единственный корневой RamFS. Раньше в VFS монтировался второй, пустой
/// экземпляр, из-за чего `ls /` был пуст, а `write_file` писал в копию `Vec`.
static ROOT_RAMFS: Lazy<Mutex<ramfs::RamFs>> = Lazy::new(|| {
    Mutex::new(ramfs::RamFs::new_root())
});

static CURRENT_DIR: Lazy<Mutex<Option<String>>> = Lazy::new(|| {
    Mutex::new(Some(String::from("/")))
});

// Глобальный VFS-менеджер (Lazy инициализируется при первом обращении)
static VFS_MANAGER: Lazy<VfsManager> = Lazy::new(VfsManager::new);

// Глобальный менеджер дисков
static DISK_MANAGER: Lazy<Mutex<DiskManager>> = Lazy::new(|| {
    Mutex::new(DiskManager::new())
});

/// Инициализация файловой системы (вызывается из main.rs)
#[cfg(not(test))]
pub fn init_filesystem() {
    let mut ramfs = ROOT_RAMFS.lock().clone();
    ramfs.mount().ok();

    // Канонический набор каталогов. Раньше здесь был «отладочный» набор
    // (/os, /os/kernel, /os/boot, /lib, /apps/*), который дублировал данные
    // команд version/uname/mount и никем не читался.
    let dirs = [
        "/dev", "/proc", "/sys", "/tmp", "/mnt", "/cfg",
        "/var", "/var/log",
        "/home", "/home/root", "/home/user",
    ];
    for dir in &dirs {
        ramfs.mkdir(dir).ok();
    }

    // /cfg — единственное место конфигурации (hostname читает его напрямую).
    let files: [(&str, &[u8]); 2] = [
        ("/cfg/hostname", b"vibra"),
        (
            "/cfg/passwd",
            b"root:x:0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:user:/home/user:/bin/sh\n",
        ),
    ];

    for (path, data) in &files {
        let _ = ramfs.remove(path);
        if ramfs.create(path).is_ok() {
            let _ = ramfs.write_data(path, data);
        }
    }

    // Инициализируем виртуальные ФС и монтируем в VFS
    let vfs = &VFS_MANAGER;

    // / — корневой RamFS. Монтируется первым и является тем же экземпляром,
    // который наполняется выше: legacy-API и VFS видят одни и те же файлы.
    match vfs.mount("/", Box::new(ramfs.clone()), false) {
        Ok(()) => crate::println!("[FS] root ramfs mounted at /"),
        Err(e) => crate::println!("[FS] root ramfs mount failed: {:?}", e),
    }

    // /proc — procfs
    let procfs = procfs::ProcFs::new();
    match vfs.mount("/proc", Box::new(procfs), true) {
        Ok(()) => crate::println!("[FS] procfs mounted at /proc"),
        Err(e) => crate::println!("[FS] procfs mount failed: {:?}", e),
    }

    // /sys — sysfs
    let sysfs = sysfs::SysFs::new();
    match vfs.mount("/sys", Box::new(sysfs), true) {
        Ok(()) => crate::println!("[FS] sysfs mounted at /sys"),
        Err(e) => crate::println!("[FS] sysfs mount failed: {:?}", e),
    }

    // /dev — devtmpfs
    let devtmpfs = devtmpfs::DevTmpFs::new();
    match vfs.mount("/dev", Box::new(devtmpfs), false) {
        Ok(()) => crate::println!("[FS] devtmpfs mounted at /dev"),
        Err(e) => crate::println!("[FS] devtmpfs mount failed: {:?}", e),
    }

    // /cfg/fstab собирается из реальной таблицы монтирования: статический
    // текст дублировал `mount` и мог разойтись с фактическим состоянием.
    write_fstab(&mut ramfs);

    // Принудительная инициализация Lazy
    Lazy::force(&VFS_MANAGER);
}

/// Register disks once, after driver and USB enumeration, before opening
/// the boot-log sink or mounting filesystems on those registrations.
#[cfg(not(test))]
pub(crate) fn init_block_devices() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static INITIALIZED: AtomicBool = AtomicBool::new(false);
    if INITIALIZED.swap(true, Ordering::AcqRel) { return; }
    let mut mgr = get_disk_manager().lock().staging();
    let found = blockdev::probe(&mut mgr);
    *DISK_MANAGER.lock() = mgr;
    if found > 0 {
        crate::println!("[FS] block devices registered: {}", found);
    }
}

/// Пересобрать `/cfg/fstab` из текущей таблицы монтирования.
#[cfg(not(test))]
fn write_fstab(ramfs: &mut ramfs::RamFs) {
    let mut body = String::from("# mountpoint  filesystem\n");
    for entry in list_mounts() {
        body.push_str(&entry);
        body.push('\n');
    }
    let _ = ramfs.remove("/cfg/fstab");
    if ramfs.create("/cfg/fstab").is_ok() {
        let _ = ramfs.write_data("/cfg/fstab", body.as_bytes());
    }
}

// ==========================================
// LEGACY API (Для совместимости со старыми командами shell)
// ==========================================

pub fn get_current_dir() -> String {
    CURRENT_DIR.lock().clone().unwrap_or_else(|| String::from("/"))
}

pub fn set_current_dir(path: &str) {
    *CURRENT_DIR.lock() = Some(String::from(path));
}

/// Предел на чтение файла целиком в память.
///
/// Раньше было 32 МиБ при куче в 4 МиБ: `cat`/`cp` файла на 10 МиБ гарантированно
/// роняли ядро в `handle_alloc_error`. Команды с потоковым выводом (`cat`)
/// этот предел не используют.
pub const MAX_READ_BYTES: usize = 2 * 1024 * 1024;

fn read_all(file: &mut dyn File) -> Result<Vec<u8>, FsError> {
    let size = file.size();
    if size > MAX_READ_BYTES {
        return Err(FsError::NotSupported);
    }
    let mut buf = alloc::vec![0u8; size];
    let mut done = 0;
    while done < size {
        let n = file.read(&mut buf[done..])?;
        if n == 0 || n > size - done { return Err(FsError::IoError); }
        done += n;
    }
    Ok(buf)
}

/// Привести путь к абсолютному виду относительно `base`.
///
/// Нужен для команд, которые получают относительный путь (`tree sub`,
/// `cat hello.txt`): VFS ищет только по абсолютным путям, а раньше такие
/// аргументы молча уходили в корневой RamFS. `tree` без аргументов вообще
/// всегда начинал с `/`.
pub fn resolve_path(base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !path.starts_with('/') {
        for part in base.split('/') {
            if !part.is_empty() {
                parts.push(part);
            }
        }
    }
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        String::from("/")
    } else {
        let mut result = String::new();
        for part in parts {
            result.push('/');
            result.push_str(part);
        }
        result
    }
}

pub fn list_dir(path: &str) -> Vec<DirEntry> {
    vfs_readdir(&resolve_path(&get_current_dir(), path)).unwrap_or_default()
}

pub fn create_file(name: &str) -> Result<(), FsError> {
    vfs_create(&resolve_path(&get_current_dir(), name))?.close()
}

pub fn open_file(name: &str) -> Result<Box<dyn File>, FsError> {
    vfs_open(&resolve_path(&get_current_dir(), name))
}

pub fn read_file(name: &str) -> Result<Vec<u8>, FsError> {
    let mut file = open_file(name)?;
    read_all(file.as_mut())
}

pub fn create_dir(name: &str) -> Result<(), FsError> {
    vfs_mkdir(&resolve_path(&get_current_dir(), name))
}

pub fn remove_dir(name: &str) -> Result<(), FsError> {
    vfs_rmdir(&resolve_path(&get_current_dir(), name))
}

pub fn remove_entry(name: &str) -> Result<(), FsError> {
    let path = resolve_path(&get_current_dir(), name);
    match vfs_remove(&path) {
        Err(FsError::IsADirectory) => vfs_rmdir(&path),
        result => result,
    }
}

pub fn dir_exists(path: &str) -> bool {
    vfs_stat(&resolve_path(&get_current_dir(), path))
        .is_ok_and(|meta| meta.file_type == FileType::Directory)
}

// ==========================================
// NEW API - Виртуальная файловая система
// ==========================================

/// Получить VFS менеджер
pub fn get_vfs_manager() -> &'static VfsManager {
    &VFS_MANAGER
}

/// Получить Disk менеджер
pub fn get_disk_manager() -> &'static Mutex<DiskManager> {
    &DISK_MANAGER
}

/// Монтировать ФС по пути
pub fn mount_fs(path: &str, fs: Box<dyn FileSystem>, readonly: bool) -> Result<(), FsError> {
    VFS_MANAGER.mount(path, fs, readonly)
}

/// Точка монтирования, в которую попадает `path` (самый длинный префикс).
pub fn mount_point_of(path: &str) -> Option<String> {
    let mt = VFS_MANAGER.mount_table.lock();
    mt.find_fs(path).map(|(idx, _)| mt.get(idx).path.clone())
}

/// Монтировать FAT32 диск (только чтение — запись на носитель пока запрещена)
#[cfg(test)]
pub fn mount_fat32(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let mut fatfs = Fat32Fs::new(disk)?;
    fatfs.mount()?;
    mount_fs(path, Box::new(fatfs), true)
}

/// Монтировать FAT32 диск с записью (используется log-приёмником и тестами).
#[cfg(test)]
pub fn mount_fat32_rw(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let mut fatfs = Fat32Fs::new_rw(disk)?;
    fatfs.mount()?;
    mount_fs(path, Box::new(fatfs), false)
}

/// Монтировать EXT2/3/4 диск (только чтение: драйвер не поддерживает запись).
pub fn mount_ext(path: &str, disk: Box<dyn DiskIo>, readonly: bool) -> Result<&'static str, FsError> {
    if !readonly {
        // Честно сообщаем, что ext-драйвер read-only, а не делаем вид, что
        // смонтировали rw и молча теряем данные.
        return Err(FsError::ReadOnly);
    }
    let mut extfs = Ext2Fs::new(disk)?;
    extfs.mount()?;
    let name = extfs.fs_type();
    mount_fs(path, Box::new(extfs), true)?;
    Ok(name)
}

/// Монтировать NTFS раздел (только чтение)
pub fn mount_ntfs(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let mut ntfs = NtfsFs::new(disk)?;
    ntfs.mount()?;
    mount_fs(path, Box::new(ntfs), true)
}

/// Смонтировать ISO9660 (CD/DVD, только чтение).
pub fn mount_iso(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let mut iso = IsoFs::new(disk)?;
    iso.mount()?;
    mount_fs(path, Box::new(iso), true)
}

/// Mount a supported single-device Btrfs volume, read-only.
pub fn mount_btrfs(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let fs = btrfs::BtrfsFs::new(disk)?;
    mount_fs(path, Box::new(fs), true)
}

/// Смонтировать exFAT (только чтение).
pub fn mount_exfat(path: &str, disk: Box<dyn DiskIo>) -> Result<(), FsError> {
    let mut exfat = ExfatFs::new(disk)?;
    exfat.mount()?;
    mount_fs(path, Box::new(exfat), true)
}

/// Open once, before probing, and retain the same admission through mount.
pub(crate) fn mount_entry(path: &str, entry: &disk_manager::DiskEntry, write: bool, fs_type: &str) -> Result<&'static str, FsError> {
    if write && !matches!(fs_type, "auto" | "fat32" | "vfat" | "vibrafs") {
        return Err(FsError::ReadOnly);
    }
    // Explicit FAT32 RW cannot alias a partition table as a superfloppy.
    if write && matches!(entry.fs_type, "mbr" | "gpt" | "partitioned" | "iso9660") { return Err(FsError::NotFound); }
    let mut disk = entry.open(write)?;
    let fs_type = if fs_type != "auto" {
        fs_type
    } else if entry.fs_type == "unknown" {
        partition::probe_fs_type(disk.as_mut())?
    } else {
        entry.fs_type
    };

    match fs_type {
        "fat32" | "vfat" => {
            // Запись на физический носитель включается только явным `rw`.
            let mut fs = if write {
                Fat32Fs::new_rw(disk)?
            } else {
                Fat32Fs::new(disk)?
            };
            fs.mount()?;
            mount_fs(path, Box::new(fs), !write)?;
            Ok("fat32")
        }
        "vibrafs" => {
            if !write { return Err(FsError::ReadOnly); }
            let mut fs = vibrafs::VibraFs::new(disk)?;
            fs.mount()?;
            mount_fs(path, Box::new(fs), false)?;
            Ok("vibrafs")
        }
        "ext" | "ext2" | "ext3" | "ext4" => {
            if write {
                return Err(FsError::ReadOnly);
            }
            let mut fs = Ext2Fs::new(disk)?;
            fs.mount()?;
            let name = fs.fs_type();
            mount_fs(path, Box::new(fs), true)?;
            Ok(name)
        }
        "ntfs" => {
            if write {
                return Err(FsError::ReadOnly);
            }
            let mut fs = NtfsFs::new(disk)?;
            fs.mount()?;
            mount_fs(path, Box::new(fs), true)?;
            Ok("ntfs")
        }
        "btrfs" => {
            if write {
                return Err(FsError::ReadOnly);
            }
            mount_btrfs(path, disk)?;
            Ok("btrfs")
        }
        "exfat" => {
            if write {
                return Err(FsError::ReadOnly);
            }
            let mut fs = ExfatFs::new(disk)?;
            fs.mount()?;
            mount_fs(path, Box::new(fs), true)?;
            Ok("exfat")
        }
        "iso9660" => {
            if write {
                return Err(FsError::ReadOnly);
            }
            let mut fs = IsoFs::new(disk)?;
            fs.mount()?;
            mount_fs(path, Box::new(fs), true)?;
            Ok("iso9660")
        }
        // FAT12/16 не поддерживаются: драйвер работает только с FAT32.
        "fat12" | "fat16" => Err(FsError::NotSupported),
        // Таблица разделов: монтировать нужно раздел, а не диск целиком.
        "gpt" | "mbr" => Err(FsError::NotFound),
        _ => Err(FsError::NotSupported),
    }
}

/// Список смонтированных ФС
pub fn list_mounts() -> Vec<String> {
    VFS_MANAGER.mount_table.lock().list()
}

/// Структурированный список монтирований: (путь, ФС, readonly).
pub fn mount_entries() -> Vec<(String, String, bool)> {
    VFS_MANAGER.mount_table.lock().list_entries()
}

/// Проверить, смонтирована ли ФС
pub fn is_mounted(path: &str) -> bool {
    VFS_MANAGER.mount_table.lock().is_mounted(path)
}

/// Найти ФС и её локальный путь, не удерживая лок таблицы.
///
/// Возвращает `(handle, путь внутри ФС, readonly)`. Лок таблицы отпускается
/// здесь же: вызывающий работает с диском уже без него.
fn resolve_fs(path: &str) -> Result<(mount::FsHandle, String, bool), FsError> {
    let mt = VFS_MANAGER.mount_table.lock();
    let (idx, relative_path) = mt.find_fs(path).ok_or(FsError::NotFound)?;
    let mount = mt.get(idx);
    let handle = mount.fs.clone();
    let readonly = mount.readonly;
    Ok((handle, relative_path, readonly))
}

/// Inspect an exact mount without holding the mount table across disk I/O.
pub fn allocation_report(path: &str, check_owners: bool) -> Result<AllocationReport, FsError> {
    let path = resolve_path(&get_current_dir(), path);
    let (handle, _) = VFS_MANAGER.mount_table.lock().exact_handle(&path)?;
    handle.with(|fs| fs.allocation_report(check_owners))
}

/// Попытаться найти и открыть файл через VFS.
pub fn vfs_open(path: &str) -> Result<Box<dyn File>, FsError> {
    let (handle, target, readonly) = resolve_fs(path)?;
    let file = handle.with(|fs| fs.open(&target))?;
    Ok(Box::new(vfs::MountedFile { inner: file, readonly, _mount: handle }))
}

/// Попытаться создать файл через VFS
pub fn vfs_create(path: &str) -> Result<Box<dyn File>, FsError> {
    let (handle, target, readonly) = resolve_fs(path)?;
    if readonly {
        return Err(FsError::ReadOnly);
    }
    let file = handle.with(|fs| fs.create(&target))?;
    Ok(Box::new(vfs::MountedFile { inner: file, readonly, _mount: handle }))
}

/// Получить содержимое директории через VFS
pub fn vfs_readdir(path: &str) -> Result<Vec<DirEntry>, FsError> {
    let (handle, target, _) = resolve_fs(path)?;
    handle.with(|fs| fs.readdir(&target))
}

/// Попытаться создать каталог через VFS.
///
/// Нужен, чтобы `mkdir /mnt/x` работал на смонтированном FAT32, а не только
/// на корневом RamFS: раньше `fs::create_dir` был жёстко привязан к
/// `LEGACY_RAMFS` и на дисковых томах каталог просто не появлялся.
pub fn vfs_mkdir(path: &str) -> Result<(), FsError> {
    let (handle, target, readonly) = resolve_fs(path)?;
    if readonly {
        return Err(FsError::ReadOnly);
    }
    handle.with(|fs| fs.mkdir(&target))
}

/// Удалить каталог через VFS.
pub fn vfs_rmdir(path: &str) -> Result<(), FsError> {
    let (handle, target, readonly) = resolve_fs(path)?;
    if readonly {
        return Err(FsError::ReadOnly);
    }
    handle.with(|fs| fs.rmdir(&target))
}

/// Удалить файл через VFS.
pub fn vfs_remove(path: &str) -> Result<(), FsError> {
    let (handle, target, readonly) = resolve_fs(path)?;
    if readonly {
        return Err(FsError::ReadOnly);
    }
    handle.with(|fs| fs.remove(&target))
}

/// Проверить существование файла через VFS
pub fn vfs_exists(path: &str) -> bool {
    vfs_stat(path).is_ok()
}

/// Получить метаданные файла через VFS
pub fn vfs_stat(path: &str) -> Result<FileMetadata, FsError> {
    let (handle, target, _) = resolve_fs(path)?;
    handle.with(|fs| fs.stat(&target))
}

/// Принудительно записать изменения ФС на носитель (если ФС это умеет).
pub fn vfs_sync(path: &str) -> Result<(), FsError> {
    let (handle, target, _) = resolve_fs(path)?;
    handle.with(|fs| fs.sync(&target))
}

/// Размонтировать точку монтирования.
pub fn vfs_unmount(path: &str) -> Result<(), FsError> {
    unmount_mode(path, false).map(|_| ())
}

/// `Some` means a known unavailable USB mount was detached despite this error.
pub fn vfs_unmount_force(path: &str) -> Result<Option<FsError>, FsError> {
    unmount_mode(path, true)
}

fn unmount_mode(path: &str, force: bool) -> Result<Option<FsError>, FsError> {
    let path = resolve_path("/", path);
    if path == "/" { return Err(FsError::PermissionDenied); }
    let (handle, readonly) = VFS_MANAGER.mount_table.lock().exact_handle(&path)?;
    // Take the driver out of circulation before counting outstanding users.
    // A racing lookup cannot reopen a detached mount after unmount succeeds.
    let mut fs = handle.0.lock().take().ok_or(FsError::Busy)?;
    let result = (|| {
        // The table and this unmount each own one reference.
        if alloc::sync::Arc::strong_count(&handle) != 2 { return Err(FsError::Busy); }
        let unsynced = match fs.unmount() {
            Ok(()) => None,
            Err(error @ FsError::IoError) if force && !readonly && fs.is_unavailable_usb() => Some(error),
            Err(error) => return Err(error),
        };
        VFS_MANAGER.mount_table.lock().remove_unmounted(&path, &handle)?;
        Ok(unsynced)
    })();
    if result.is_err() { *handle.0.lock() = Some(fs); }
    result
}
