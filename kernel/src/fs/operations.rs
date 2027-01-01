//! Публикация файла только после успешной записи всех данных.
use super::*;
use alloc::sync::Arc;

pub(super) fn write_all(dst: &mut dyn PendingWrite, mut data: &[u8]) -> Result<(), FsError> {
    while !data.is_empty() {
        let n = dst.write(data)?;
        if n == 0 || n > data.len() {
            return Err(FsError::IoError);
        }
        data = &data[n..];
    }
    Ok(())
}

pub(super) fn publish<T>(
    mut dst: Box<dyn PendingWrite>,
    fill: impl FnOnce(&mut dyn PendingWrite) -> Result<T, FsError>,
) -> Result<T, FsError> {
    match fill(&mut *dst) {
        Ok(value) => {
            dst.commit()?;
            Ok(value)
        }
        Err(error) => {
            dst.abort()?;
            Err(error)
        }
    }
}

fn save(name: &str, data: &[u8], replace: bool) -> Result<(), FsError> {
    let path = resolve_path(&get_current_dir(), name);
    let (handle, target, ro) = resolve_fs(&path)?;
    if ro {
        return Err(FsError::ReadOnly);
    }
    let dst = handle.with(|fs| fs.stage(&target, replace))?;
    publish(dst, |file| write_all(file, data))
}

pub fn write_file(name: &str, data: &[u8]) -> Result<(), FsError> {
    save(name, data, true)
}

pub fn write_new_file(name: &str, data: &[u8]) -> Result<(), FsError> {
    save(name, data, false)
}

/// Автоматическое зеркало не должно следовать за mount поверх /var/log.
pub(crate) fn write_ram_log(path: &str, data: &[u8]) -> Result<(), FsError> {
    let dst = ROOT_RAMFS.lock().stage_log(path)?;
    publish(dst, |file| write_all(file, data))
}

/// true — создан новый файл, false — обновлено время существующего.
pub fn touch_file(name: &str) -> Result<bool, FsError> {
    let path = resolve_path(&get_current_dir(), name);
    let (handle, target, ro) = resolve_fs(&path)?;
    if ro {
        return Err(FsError::ReadOnly);
    }
    handle.with(|fs| match fs.touch(&target) {
        Ok(()) => Ok(false),
        Err(FsError::NotFound) => {
            fs.create(&target)?.close()?;
            Ok(true)
        }
        Err(e) => Err(e),
    })
}

#[derive(Debug)]
pub struct TransferError {
    pub error: FsError,
    pub phase: &'static str,
    pub cleanup: Option<FsError>,
    pub(super) entry: Option<(String, String)>,
}

impl TransferError {
    pub(super) fn at(phase: &'static str) -> impl FnOnce(FsError) -> Self {
        move |error| Self { error, phase, cleanup: None, entry: None }
    }
}

impl From<FsError> for TransferError {
    fn from(error: FsError) -> Self {
        Self::at("checking paths")(error)
    }
}

impl core::fmt::Display for TransferError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({})", self.error, self.phase)?;
        if let Some(error) = self.cleanup {
            write!(f, ". Staged data cleanup failed: {}", error)?;
        }
        if let Some((source, dest)) = &self.entry {
            write!(f, " [{source} -> {dest}]")?;
        }
        Ok(())
    }
}

pub(super) fn stream(src: &mut dyn File, dst: &mut dyn PendingWrite) -> Result<u64, TransferError> {
    let size = src.size();
    let mut buf = alloc::vec![0; 16 * 1024];
    let mut total = 0;
    loop {
        if crate::poll_cancel() {
            return Err(TransferError::at("copying data")(FsError::Cancelled));
        }
        let n = src.read(&mut buf).map_err(TransferError::at("reading source data"))?;
        if n == 0 {
            break;
        }
        if n > buf.len() || n > size - total {
            return Err(TransferError::at("reading source data")(FsError::IoError));
        }
        write_all(dst, &buf[..n]).map_err(TransferError::at("writing destination data"))?;
        total += n;
    }
    if total != size {
        return Err(TransferError::at("reading source data")(FsError::IoError));
    }
    Ok(total as u64)
}

pub(super) fn same_volume(from: &mount::FsHandle, to: &mount::FsHandle) -> Result<bool, FsError> {
    if Arc::ptr_eq(from, to) {
        return Ok(true);
    }
    let Some(id) = from.with(|fs| Ok(fs.volume_id()))? else { return Ok(false) };
    to.with(|fs| Ok(fs.volume_id() == Some(id)))
}

pub(super) fn transfer_file(source: &str, dest: &str, moving: bool) -> Result<u64, TransferError> {
    let (from, src, src_ro) = resolve_fs(source).map_err(TransferError::at("resolving source"))?;
    let (to, dst, dst_ro) = resolve_fs(dest).map_err(TransferError::at("resolving destination"))?;
    let meta = from.with(|fs| fs.stat(&src)).map_err(TransferError::at("checking source"))?;
    match meta.file_type {
        FileType::File => {}
        FileType::Directory => return Err(FsError::IsADirectory.into()),
        _ => return Err(FsError::NotSupported.into()),
    }
    let same_volume = same_volume(&from, &to)?;
    if same_volume && from.with(|fs| fs.same_file(&src, &dst))? {
        return Err(FsError::SameFile.into());
    }
    if dst_ro || (moving && src_ro) {
        return Err(FsError::ReadOnly.into());
    }
    if moving {
        from.with(|fs| {
            fs.check_move_source(&src)?;
            fs.check_move_volume()
        }).map_err(TransferError::at("checking move source"))?;
    }
    if moving && same_volume {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled.into());
        }
        match from.with(|fs| fs.rename(&src, &dst)) {
            Ok(()) => return Ok(meta.size as u64),
            Err(FsError::NotSupported) => {} // FAT32 cannot rename every file in place.
            Err(error) => return Err(TransferError::at("renaming source")(error)),
        }
    }

    let mut input = from.with(|fs| fs.open(&src)).map_err(TransferError::at("opening source"))?;
    if input.size() != meta.size && meta.size != 0 {
        return Err(TransferError::at("opening source")(FsError::IoError));
    }
    let mut output = to.with(|fs| fs.stage(&dst, true))
        .map_err(TransferError::at("preparing destination"))?;
    let filled = (|| {
        let bytes = stream(&mut *input, &mut *output)?;
        input.close().map_err(TransferError::at("closing source"))?;
        if crate::poll_cancel() {
            return Err(TransferError::at("before publishing destination")(FsError::Cancelled));
        }
        Ok(bytes)
    })();
    let count = match filled {
        Ok(bytes) => {
            output.commit_transfer().map_err(|e| TransferError {
                error: e.error, phase: e.phase, cleanup: e.cleanup, entry: None,
            })?;
            bytes
        }
        Err(mut error) => {
            error.cleanup = output.abort().err();
            return Err(error);
        }
    };
    if moving {
        // После публикации нельзя откатывать назначение, даже если unlink не удался.
        to.with(|fs| fs.sync(&dst)).map_err(TransferError::at("syncing destination"))?;
        if crate::poll_cancel() {
            return Err(TransferError::at("destination published, source kept")(FsError::Cancelled));
        }
        from.with(|fs| fs.remove(&src)).map_err(TransferError::at("removing source"))?;
    }
    Ok(count)
}

#[cfg(test)]
pub fn copy_file(source: &str, dest: &str) -> Result<u64, FsError> {
    let cwd = get_current_dir();
    transfer_file(&resolve_path(&cwd, source), &resolve_path(&cwd, dest), false).map_err(|e| e.error)
}

#[cfg(test)]
pub fn move_file(source: &str, dest: &str) -> Result<(), FsError> {
    let cwd = get_current_dir();
    transfer_file(&resolve_path(&cwd, source), &resolve_path(&cwd, dest), true)
        .map(|_| ()).map_err(|e| e.error)
}

#[cfg(test)]
mod file_operations {
    use super::*;

    #[test]
    fn ram_mirror_reserves_both_paths_and_bypasses_overmounts() {
        let mut root = ROOT_RAMFS.lock().clone();
        root.mount().unwrap();
        root.mkdir("/var").unwrap();
        root.mkdir("/var/log").unwrap();
        for name in ["boot.log", "shell.log"] {
            let path = alloc::format!("/var/log/{name}");
            assert!(matches!(root.create(&path), Err(FsError::ReadOnly)));
            write_ram_log(&path, b"journal").unwrap();
            assert_eq!(root.open(&path).unwrap().write(b"bad"), Err(FsError::ReadOnly));
            assert!(matches!(root.stage(&path, true), Err(FsError::ReadOnly)));
            assert_eq!(root.rename(&path, "/away"), Err(FsError::ReadOnly));
            assert_eq!(root.remove(&path), Err(FsError::ReadOnly));
            assert_eq!(root.read_data(&path).unwrap(), b"journal");
        }
        let mut mounted = RamFs::new();
        mounted.mount().unwrap();
        mounted.create("/boot.log").unwrap().write(b"canary").unwrap();
        mount_fs("/var/log", Box::new(mounted.clone()), false).unwrap();
        write_ram_log("/var/log/boot.log", b"mirror update").unwrap();
        assert_eq!(mounted.read_data("/boot.log").unwrap(), b"canary");
        assert_eq!(root.read_data("/var/log/boot.log").unwrap(), b"mirror update");
        assert_eq!(write_ram_log("/cfg/hostname", b"bad"), Err(FsError::PermissionDenied));
        vfs_unmount("/var/log").unwrap();
    }

    struct ShortWriter(Vec<u8>, usize);
    impl PendingWrite for ShortWriter {
        fn write(&mut self, data: &[u8]) -> Result<usize, FsError> {
            let count = data.len().min(self.1);
            self.0.extend_from_slice(&data[..count]);
            Ok(count)
        }
        fn commit(self: Box<Self>) -> Result<(), FsError> {
            unreachable!()
        }
        fn abort(self: Box<Self>) -> Result<(), FsError> {
            unreachable!()
        }
    }

    #[test]
    fn write_all_retries_short_writes_and_rejects_stalls() {
        let mut dst = ShortWriter(Vec::new(), 2);
        write_all(&mut dst, b"vibra").unwrap();
        assert_eq!(dst.0, b"vibra");
        dst.1 = 0;
        assert_eq!(write_all(&mut dst, b"x"), Err(FsError::IoError));
    }
}

/// Only publish a new download after the producer confirms the entire stream.
pub(crate) fn download(
    name: &str,
    fill: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<(), FsError>) -> Result<usize, FsError>,
) -> Result<usize, FsError> {
    let path = resolve_path(&get_current_dir(), name);
    let (handle, target, ro) = resolve_fs(&path)?;
    if ro { return Err(FsError::ReadOnly); }
    let pending = handle.with(|fs| {
        if !matches!(fs.name(), "fat32" | "ramfs") { return Err(FsError::NotSupported); }
        fs.stage(&target, false)
    })?;
    publish(pending, |file| {
        let count = fill(&mut |chunk| write_all(file, chunk))?;
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        Ok(count)
    })
}
