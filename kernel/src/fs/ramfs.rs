// RamFS — файловая система в памяти.
//
// Одна и та же ФС должна быть видна и через VFS (mount "/"), и через legacy-API
// (`fs::write_file`, `hostname`, `/var/log/boot.log`). Поэтому состояние живёт за
// `Arc<Mutex<RamFsInner>>`, а открытый файл хранит путь и тот же `Arc` — запись
// через handle попадает в каталог, а не в отдельную копию `Vec<u8>`.

use super::vfs::*;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::boxed::Box;
use spin::Mutex;

fn file_time() -> u64 {
    crate::timer::wall_clock().map_or(0, |time| time.unix)
}

/// Внутреннее представление записи.
#[derive(Clone)]
struct RamFsEntry {
    name: String,
    file_type: FileType,
    data: Vec<u8>,
    created: u64,
    modified: u64,
}

impl RamFsEntry {
    fn new_file(name: &str) -> Self {
        RamFsEntry {
            name: String::from(name),
            file_type: FileType::File,
            data: Vec::new(),
            created: 0,
            modified: 0,
        }
    }

    fn new_dir(name: &str) -> Self {
        RamFsEntry {
            name: String::from(name),
            file_type: FileType::Directory,
            data: Vec::new(),
            created: 0,
            modified: 0,
        }
    }
}

struct RamFsInner {
    entries: Vec<RamFsEntry>,
    mounted: bool,
}

/// Файловая система в памяти. Клон — дешёвая копия `Arc`, состояние общее.
#[derive(Clone)]
pub struct RamFs {
    inner: Arc<Mutex<RamFsInner>>,
    root: bool,
}

impl RamFs {
    pub fn new() -> Self {
        RamFs {
            root: false,
            inner: Arc::new(Mutex::new(RamFsInner {
                entries: Vec::new(),
                mounted: false,
            })),
        }
    }

    pub(super) fn new_root() -> Self {
        Self { root: true, ..Self::new() }
    }

    fn reserved(&self, path: &str) -> bool {
        self.root && matches!(path, "/var/log/boot.log" | "/var/log/shell.log")
    }

    pub(super) fn stage_log(&self, path: &str) -> Result<Box<dyn PendingWrite>, FsError> {
        if !self.reserved(path) { return Err(FsError::PermissionDenied); }
        self.stage_file(path.into(), true)
    }

    fn stage_file(&self, path: String, replace: bool) -> Result<Box<dyn PendingWrite>, FsError> {
        let inner = self.inner.lock();
        if !parent_exists(&inner.entries, &path) { return Err(FsError::NotFound); }
        if let Some(entry) = inner.entries.iter().find(|e| e.name == path) {
            if entry.file_type != FileType::File { return Err(FsError::IsADirectory); }
            if !replace { return Err(FsError::AlreadyExists); }
        }
        Ok(Box::new(RamWrite { fs: self.clone(), file: RamFsEntry::new_file(&path), replace }))
    }

    /// Записать данные в существующий файл напрямую (для init).
    pub fn write_data(&self, path: &str, data: &[u8]) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        let mut inner = self.inner.lock();

        for entry in &mut inner.entries {
            if entry.name == path && entry.file_type == FileType::File {
                entry.data.clear();
                entry.data.extend_from_slice(data);
                return Ok(());
            }
        }
        Err(FsError::NotFound)
    }

    /// Содержимое файла (для диагностики и тестов).
    pub fn read_data(&self, path: &str) -> Result<Vec<u8>, FsError> {
        let path = normalize_path(path);
        let inner = self.inner.lock();
        inner
            .entries
            .iter()
            .find(|e| e.name == path && e.file_type == FileType::File)
            .map(|e| e.data.clone())
            .ok_or(FsError::NotFound)
    }
}

impl Default for RamFs {
    fn default() -> Self {
        Self::new()
    }
}

struct RamWrite {
    fs: RamFs,
    file: RamFsEntry,
    replace: bool,
}

impl PendingWrite for RamWrite {
    fn write(&mut self, data: &[u8]) -> Result<usize, FsError> {
        self.file.data.try_reserve(data.len()).map_err(|_| FsError::DiskFull)?;
        self.file.data.extend_from_slice(data);
        Ok(data.len())
    }

    fn commit(mut self: Box<Self>) -> Result<(), FsError> {
        let mut inner = self.fs.inner.lock();
        let entries = &mut inner.entries;
        self.file.modified = file_time();
        if let Some(old) = entries.iter_mut().find(|e| e.name == self.file.name) {
            if old.file_type != FileType::File { return Err(FsError::IsADirectory); }
            if !self.replace { return Err(FsError::AlreadyExists); }
            self.file.created = old.created;
            *old = self.file;
        } else {
            if !parent_exists(entries, &self.file.name) { return Err(FsError::NotFound); }
            self.file.created = self.file.modified;
            entries.try_reserve(1).map_err(|_| FsError::DiskFull)?;
            entries.push(self.file);
        }
        Ok(())
    }

    fn abort(self: Box<Self>) -> Result<(), FsError> {
        // Буфер принадлежит только этой операции, в entries его ещё нет.
        drop(self);
        Ok(())
    }
}

impl FileSystem for RamFs {
    fn name(&self) -> &str {
        "ramfs"
    }

    fn mount(&mut self) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        inner.mounted = true;
        // Создаём корневую директорию
        if !inner.entries.iter().any(|e| e.name == "/") {
            inner.entries.push(RamFsEntry::new_dir("/"));
        }
        Ok(())
    }

    fn unmount(&mut self) -> Result<(), FsError> {
        self.inner.lock().mounted = false;
        Ok(())
    }

    fn open(&self, path: &str) -> Result<Box<dyn File>, FsError> {
        let path = normalize_path(path);
        let writable = !self.reserved(&path);
        let inner = self.inner.lock();

        if inner
            .entries
            .iter()
            .any(|e| e.name == path && e.file_type == FileType::File)
        {
            drop(inner);
            return Ok(Box::new(RamFsFile {
                inner: self.inner.clone(),
                path,
                position: 0,
                writable,
            }));
        }

        Err(FsError::NotFound)
    }

    fn create(&mut self, path: &str) -> Result<Box<dyn File>, FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        let mut inner = self.inner.lock();

        if inner.entries.iter().any(|e| e.name == path) {
            return Err(FsError::AlreadyExists);
        }
        if !parent_exists(&inner.entries, &path) {
            return Err(FsError::NotFound);
        }

        inner.entries.push(RamFsEntry::new_file(&path));
        drop(inner);

        Ok(Box::new(RamFsFile {
            inner: self.inner.clone(),
            path,
            position: 0,
            writable: true,
        }))
    }

    fn volume_id(&self) -> Option<(usize, u64)> {
        Some((Arc::as_ptr(&self.inner) as usize, 0))
    }

    fn stage(&self, path: &str, replace: bool) -> Result<Box<dyn PendingWrite>, FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        self.stage_file(path, replace)
    }

    fn check_move_source(&self, path: &str) -> Result<(), FsError> {
        if self.reserved(&normalize_path(path)) { return Err(FsError::ReadOnly); }
        Ok(())
    }

    fn rename(&mut self, source: &str, dest: &str) -> Result<(), FsError> {
        let source = normalize_path(source);
        let dest = normalize_path(dest);
        if self.reserved(&source) || self.reserved(&dest) { return Err(FsError::ReadOnly); }
        let mut inner = self.inner.lock();
        let entries = &mut inner.entries;
        let src = entries.iter().position(|e| e.name == source).ok_or(FsError::NotFound)?;
        if entries[src].file_type != FileType::File { return Err(FsError::IsADirectory); }
        if source == dest { return Err(FsError::SameFile); }
        if !parent_exists(entries, &dest) { return Err(FsError::NotFound); }
        let dst = entries.iter().position(|e| e.name == dest);
        if dst.is_some_and(|i| entries[i].file_type != FileType::File) {
            return Err(FsError::IsADirectory);
        }
        // Под одним локом, без копирования содержимого и без промежуточного unlink.
        entries[src].name = dest;
        if let Some(i) = dst { entries.swap_remove(i); }
        Ok(())
    }

    fn touch(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        let mut inner = self.inner.lock();
        let entry = inner.entries.iter_mut().find(|e| e.name == path).ok_or(FsError::NotFound)?;
        if entry.file_type != FileType::File { return Err(FsError::IsADirectory); }
        entry.modified = file_time();
        Ok(())
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        if path == "/" {
            return Err(FsError::PermissionDenied);
        }
        let mut inner = self.inner.lock();

        if let Some(pos) = inner.entries.iter().position(|e| e.name == path) {
            if inner.entries[pos].file_type == FileType::Directory {
                return Err(FsError::IsADirectory);
            }
            inner.entries.remove(pos);
            Ok(())
        } else {
            Err(FsError::NotFound)
        }
    }

    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.reserved(&path) { return Err(FsError::ReadOnly); }
        if path == "/" {
            return Err(FsError::AlreadyExists);
        }
        let mut inner = self.inner.lock();

        if inner.entries.iter().any(|e| e.name == path) {
            return Err(FsError::AlreadyExists);
        }
        if !parent_exists(&inner.entries, &path) {
            return Err(FsError::NotFound);
        }

        inner.entries.push(RamFsEntry::new_dir(&path));
        Ok(())
    }

    fn rmdir(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.root && matches!(path.as_str(), "/var" | "/var/log") { return Err(FsError::PermissionDenied); }
        if path == "/" {
            return Err(FsError::PermissionDenied);
        }
        let mut inner = self.inner.lock();

        let Some(pos) = inner.entries.iter().position(|e| e.name == path) else {
            return Err(FsError::NotFound);
        };
        if inner.entries[pos].file_type != FileType::Directory {
            return Err(FsError::NotADirectory);
        }

        // Проверяем, пуста ли директория. Сравнение по границе компонента:
        // иначе `/foo` считался бы родителем `/foobar`.
        let prefix = format!("{}/", path);
        let has_children = inner
            .entries
            .iter()
            .any(|e| e.name != path && e.name.starts_with(&prefix));

        if has_children {
            return Err(FsError::NotEmpty);
        }

        inner.entries.remove(pos);
        Ok(())
    }

    fn readdir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let path = normalize_path(path);
        let inner = self.inner.lock();

        let dir = inner.entries.iter().find(|e| e.name == path).ok_or(FsError::NotFound)?;
        if dir.file_type != FileType::Directory {
            return Err(FsError::NotADirectory);
        }

        let prefix = if path == "/" {
            String::from("/")
        } else {
            format!("{}/", path)
        };

        let mut entries = Vec::new();
        for entry in &inner.entries {
            if entry.name == path || !entry.name.starts_with(&prefix) {
                continue;
            }
            let relative = &entry.name[prefix.len()..];
            // Только прямые потомки.
            if relative.is_empty() || relative.contains('/') {
                continue;
            }

            let perms = if entry.file_type == FileType::Directory {
                0o755
            } else {
                0o644
            };
            entries.push(DirEntry {
                name: relative.to_string(),
                file_type: entry.file_type,
                size: entry.data.len(),
                permissions: Permissions::new(perms),
                uid: 0,
                gid: 0,
            });
        }

        Ok(entries)
    }

    fn exists(&self, path: &str) -> bool {
        let path = normalize_path(path);
        self.inner.lock().entries.iter().any(|e| e.name == path)
    }

    fn stat(&self, path: &str) -> Result<FileMetadata, FsError> {
        let path = normalize_path(path);
        let inner = self.inner.lock();

        for entry in &inner.entries {
            if entry.name == path {
                let perms = if entry.file_type == FileType::Directory {
                    0o755
                } else {
                    0o644
                };
                return Ok(FileMetadata {
                    name: entry.name.clone(),
                    file_type: entry.file_type,
                    size: entry.data.len(),
                    permissions: Permissions::new(perms),
                    uid: 0,
                    gid: 0,
                    created: entry.created,
                    modified: entry.modified,
                });
            }
        }

        Err(FsError::NotFound)
    }
}

/// Существует ли родительский каталог для `path`.
fn parent_exists(entries: &[RamFsEntry], path: &str) -> bool {
    let parent = match path.rfind('/') {
        Some(0) => "/",
        Some(index) => &path[..index],
        None => "/",
    };
    entries
        .iter()
        .any(|e| e.name == parent && e.file_type == FileType::Directory)
}

/// Файл в RamFS. Держит путь и общее состояние ФС, а не копию данных.
pub struct RamFsFile {
    inner: Arc<Mutex<RamFsInner>>,
    path: String,
    position: u64,
    writable: bool,
}

impl RamFsFile {
    fn entry_len(inner: &RamFsInner, path: &str) -> usize {
        inner
            .entries
            .iter()
            .find(|e| e.name == path && e.file_type == FileType::File)
            .map(|e| e.data.len())
            .unwrap_or(0)
    }
}

impl File for RamFsFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        let inner = self.inner.lock();
        let entry = inner
            .entries
            .iter()
            .find(|e| e.name == self.path && e.file_type == FileType::File)
            .ok_or(FsError::NotFound)?;

        let pos = self.position as usize;
        if pos >= entry.data.len() {
            return Ok(0);
        }

        let to_read = buf.len().min(entry.data.len() - pos);
        buf[..to_read].copy_from_slice(&entry.data[pos..pos + to_read]);
        self.position += to_read as u64;
        Ok(to_read)
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, FsError> {
        if !self.writable {
            return Err(FsError::ReadOnly);
        }

        let mut inner = self.inner.lock();
        let entry = inner
            .entries
            .iter_mut()
            .find(|e| e.name == self.path && e.file_type == FileType::File)
            .ok_or(FsError::NotFound)?;

        let pos = self.position as usize;
        let end = pos.checked_add(buf.len()).ok_or(FsError::DiskFull)?;
        if end > entry.data.len() {
            entry.data.try_reserve(end - entry.data.len()).map_err(|_| FsError::DiskFull)?;
            entry.data.resize(end, 0);
        }
        entry.data[pos..pos + buf.len()].copy_from_slice(buf);
        self.position += buf.len() as u64;
        Ok(buf.len())
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64, FsError> {
        let len = Self::entry_len(&self.inner.lock(), &self.path);
        let new_pos = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::Current(offset) => self.position as i64 + offset,
            SeekFrom::End(offset) => len as i64 + offset,
        };

        if new_pos < 0 {
            return Err(FsError::InvalidPath);
        }

        self.position = new_pos as u64;
        Ok(self.position)
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn size(&self) -> usize {
        Self::entry_len(&self.inner.lock(), &self.path)
    }
}

/// Нормализация пути: `/a/./b/../c` → `/a/c`, всегда абсолютный.
pub fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();

    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }

    if parts.is_empty() {
        return String::from("/");
    }

    let mut normalized = String::new();
    for part in parts {
        normalized.push('/');
        normalized.push_str(part);
    }
    normalized
}
