// src/fs/mount.rs - Mount point management
//
// Управляет точками монтирования файловых систем.
// Позволяет монтировать несколько ФС в единую иерархию.

use super::vfs::{FileSystem, FsError};
use alloc::string::String;
use alloc::vec::Vec;
use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use core::fmt;
use super::slot::IoSlot;

pub type FsHandle = Arc<IoSlot<Box<dyn FileSystem>>>;

/// Точка монтирования
pub struct MountPoint {
    pub path: String,
    name: String,
    pub fs: FsHandle,
    pub readonly: bool,
}

impl MountPoint {
    pub fn new(path: &str, fs: Box<dyn FileSystem>, readonly: bool) -> Self {
        Self {
            path: String::from(path),
            name: String::from(fs.name()),
            fs: Arc::new(IoSlot::new(fs)),
            readonly,
        }
    }

    /// Имя ФС для листинга, без удержания лока на время I/O.
    pub fn fs_name(&self) -> String {
        self.name.clone()
    }
}

impl fmt::Display for MountPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} -> {} (readonly: {})", self.path, self.fs_name(), self.readonly)
    }
}

/// Таблица монтирования
pub struct MountTable {
    mounts: Vec<MountPoint>,
}

impl MountTable {
    pub const fn new() -> Self {
        Self { mounts: Vec::new() }
    }
    
    /// Монтирование файловой системы
    pub fn mount(&mut self, path: &str, fs: Box<dyn FileSystem>, readonly: bool) -> Result<(), FsError> {
        // Нормализуем путь
        let path = super::resolve_path("/", path);
        
        // Проверяем, что путь ещё не занят
        for mp in &self.mounts {
            if mp.path == path {
                return Err(FsError::AlreadyExists);
            }
        }
        
        self.mounts.push(MountPoint::new(&path, fs, readonly));
        Ok(())
    }
    
    /// Универсальное монтирование (по умолчанию read-write)
    pub fn mount_rw(&mut self, path: &str, fs: Box<dyn FileSystem>) -> Result<(), FsError> {
        self.mount(path, fs, false)
    }
    
    /// Монтирование только для чтения
    pub fn mount_ro(&mut self, path: &str, fs: Box<dyn FileSystem>) -> Result<(), FsError> {
        self.mount(path, fs, true)
    }
    
    /// Exact lookup for unmount. Prefix resolution could select the parent.
    pub(super) fn exact_handle(&self, path: &str) -> Result<(FsHandle, bool), FsError> {
        self.mounts.iter().find(|mp| mp.path == path)
            .map(|mp| (mp.fs.clone(), mp.readonly)).ok_or(FsError::NotFound)
    }

    /// Remove only the exact filesystem checked by the caller.
    pub(super) fn remove_unmounted(&mut self, path: &str, handle: &FsHandle) -> Result<(), FsError> {
        if let Some(pos) = self.mounts.iter().position(|mp| mp.path == path && Arc::ptr_eq(&mp.fs, handle)) {
            self.mounts.remove(pos);
            Ok(())
        } else {
            Err(FsError::NotFound)
        }
    }
    
    /// Найти ФС для пути
    /// Возвращает (индекс точки монтирования, относительный путь внутри ФС)
    pub fn find_fs(&self, path: &str) -> Option<(usize, String)> {
        let path = super::resolve_path("/", path);
        let (idx, mp) = self.mounts.iter().enumerate()
            .filter(|(_, mp)| mp.path == "/" || path == mp.path ||
                path.strip_prefix(&mp.path).is_some_and(|rest| rest.starts_with('/')))
            .max_by_key(|(_, mp)| mp.path.len())?;
        let local = if mp.path == "/" { path }
            else if path == mp.path { String::from("/") }
            else { String::from(&path[mp.path.len()..]) };
        Some((idx, local))
    }

    /// Получить точку монтирования по индексу
    pub fn get(&self, idx: usize) -> &MountPoint {
        &self.mounts[idx]
    }

    /// Получить точку монтирования по индексу (изменяемо)
    pub fn get_mut(&mut self, idx: usize) -> &mut MountPoint {
        &mut self.mounts[idx]
    }

    /// Список всех точек монтирования (строки для вывода)
    pub fn list(&self) -> Vec<String> {
        self.mounts.iter().map(|m| format!("{}", m)).collect()
    }

    /// Структурированный список для `df`: (путь, имя ФС, readonly).
    pub fn list_entries(&self) -> Vec<(String, String, bool)> {
        self.mounts
            .iter()
            .map(|m| (m.path.clone(), m.fs_name(), m.readonly))
            .collect()
    }

    /// Проверить, смонтирован ли путь
    pub fn is_mounted(&self, path: &str) -> bool {
        let path = super::resolve_path("/", path);
        self.mounts.iter().any(|m| m.path == path)
    }
    
    /// Количество смонтированных ФС
    pub fn count(&self) -> usize {
        self.mounts.len()
    }
}

impl Default for MountTable {
    fn default() -> Self {
        Self::new()
    }
}
