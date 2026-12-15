//! Публикация файла только после успешной записи всех данных.
use super::*;
use alloc::sync::Arc;

fn write_all(dst: &mut dyn PendingWrite, mut data: &[u8]) -> Result<(), FsError> {
    while !data.is_empty() {
        let n = dst.write(data)?;
        if n == 0 || n > data.len() {
            return Err(FsError::IoError);
        }
        data = &data[n..];
    }
    Ok(())
}

fn publish<T>(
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
pub fn write_ram_log(path: &str, data: &[u8]) -> Result<(), FsError> {
    let dst = ROOT_RAMFS.lock().stage(path, true)?;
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

fn stream(src: &mut dyn File, dst: &mut dyn PendingWrite) -> Result<u64, FsError> {
    let size = src.size();
    let mut buf = alloc::vec![0; 16 * 1024];
    let mut total = 0;
    loop {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if n > buf.len() || n > size - total {
            return Err(FsError::IoError);
        }
        write_all(dst, &buf[..n])?;
        total += n;
    }
    if total != size {
        return Err(FsError::IoError);
    }
    Ok(total as u64)
}

fn transfer(source: &str, dest: &str, moving: bool) -> Result<u64, FsError> {
    let cwd = get_current_dir();
    let (from, src, src_ro) = resolve_fs(&resolve_path(&cwd, source))?;
    let (to, dst, dst_ro) = resolve_fs(&resolve_path(&cwd, dest))?;
    let meta = from.with(|fs| fs.stat(&src))?;
    match meta.file_type {
        FileType::File => {}
        FileType::Directory => return Err(FsError::IsADirectory),
        _ => return Err(FsError::NotSupported),
    }
    let same_volume = Arc::ptr_eq(&from, &to)
        || match from.with(|fs| Ok(fs.volume_id()))? {
            Some(id) => to.with(|fs| Ok(fs.volume_id() == Some(id)))?,
            None => false,
        };
    if same_volume && from.with(|fs| fs.same_file(&src, &dst))? {
        return Err(FsError::SameFile);
    }
    if dst_ro || (moving && src_ro) {
        return Err(FsError::ReadOnly);
    }
    if moving && same_volume {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        from.with(|fs| fs.rename(&src, &dst))?;
        return Ok(meta.size as u64);
    }

    let mut input = from.with(|fs| fs.open(&src))?;
    if input.size() != meta.size && meta.size != 0 {
        return Err(FsError::IoError);
    }
    let output = to.with(|fs| fs.stage(&dst, true))?;
    let count = publish(output, |out| {
        let bytes = stream(&mut *input, out)?;
        input.close()?;
        Ok(bytes)
    })?;
    if moving {
        // После публикации нельзя откатывать назначение, даже если unlink не удался.
        to.with(|fs| fs.sync(&dst))?;
        from.with(|fs| fs.remove(&src))?;
    }
    Ok(count)
}

pub fn copy_file(source: &str, dest: &str) -> Result<u64, FsError> {
    transfer(source, dest, false)
}

pub fn move_file(source: &str, dest: &str) -> Result<(), FsError> {
    transfer(source, dest, true).map(|_| ())
}

#[cfg(test)]
mod file_operations {
    use super::*;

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
