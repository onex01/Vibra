//! File-level UEFI installation. No partition table or format operations.
use super::{
    settings::{self, Settings},
    *,
};
use alloc::format;

const EFI: &str = "/EFI/BOOT/BOOTX64.EFI";
const KERNEL: &str = "/kernel.elf";
const LIMINE: &str = "/limine/limine.conf";

fn present(fs: &dyn FileSystem, path: &str) -> Result<bool, FsError> {
    match fs.stat(path) {
        Ok(_) => Ok(true),
        Err(FsError::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

fn source_file(fs: &dyn FileSystem, path: &str, magic: &[u8]) -> Result<Box<dyn File>, FsError> {
    let mut file = fs.open(path)?;
    let mut header = [0; 64];
    if file.read(&mut header)? != header.len() || !header.starts_with(magic) {
        return Err(FsError::InvalidPath);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

fn copy_checked(
    mut src: Box<dyn File>,
    dst: &mut dyn FileSystem,
    path: &str,
) -> Result<(), FsError> {
    let mut output = dst.stage(path, false)?;
    if let Err(e) = operations::stream(src.as_mut(), output.as_mut()) {
        output.abort()?;
        return Err(e.error);
    }
    output
        .commit_transfer()
        .map_err(|e| e.cleanup.unwrap_or(e.error))?;
    dst.sync(path)?;
    src.seek(SeekFrom::Start(0))?;
    let mut check = dst.open(path)?;
    if check.size() != src.size() {
        return Err(FsError::IoError);
    }
    let mut a = alloc::vec![0;16*1024];
    let mut b = alloc::vec![0;a.len()];
    let mut left = src.size();
    while left > 0 {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let n = src.read(&mut a)?;
        if n == 0 || n > left || n > b.len() || check.read(&mut b[..n])? != n || a[..n] != b[..n] {
            return Err(FsError::IoError);
        }
        left -= n;
    }
    check.close()?;
    src.close()
}

fn populate(
    src: &dyn FileSystem,
    dst: &mut dyn FileSystem,
    settings: &Settings,
) -> Result<u32, FsError> {
    let serial = dst.fat_serial().ok_or(FsError::NotSupported)?;
    // ISO9660 without Rock Ridge can expose upper case names only.
    let kernel = if present(src, KERNEL)? {
        KERNEL
    } else {
        "/KERNEL.ELF"
    };
    let kernel = source_file(src, kernel, b"\x7fELF\x02\x01")?;
    let loader = source_file(src, EFI, b"MZ")?;
    // Avoid taking over another installation or a different Limine config.
    for path in [
        KERNEL,
        EFI,
        LIMINE,
        settings::PATH,
        "/limine.conf",
        "/boot/limine.conf",
        "/boot/limine/limine.conf",
        "/EFI/BOOT/limine.conf",
    ] {
        if present(dst, path)? {
            return Err(FsError::AlreadyExists);
        }
    }
    for dir in ["/EFI", "/EFI/BOOT", "/limine"] {
        if present(dst, dir)? && dst.stat(dir)?.file_type != FileType::Directory {
            return Err(FsError::NotADirectory);
        }
    }
    if crate::poll_cancel() {
        return Err(FsError::Cancelled);
    }
    // Only create new names. Publish the fallback loader last.
    copy_checked(kernel, dst, KERNEL)?;
    settings::store(
        dst,
        settings::PATH,
        settings.encode(serial).as_bytes(),
        false,
    )?;
    for dir in ["/EFI", "/EFI/BOOT", "/limine"] {
        if !present(dst, dir)? {
            dst.mkdir(dir)?;
        }
    }
    let conf = format!(
        "timeout: 0\ngraphics: yes\n\n/Vibra\n    protocol: limine\n    kernel_path: boot():/kernel.elf\n    cmdline: log=ram config={serial:08X}\n"
    );
    settings::store(dst, LIMINE, conf.as_bytes(), false)?;
    copy_checked(loader, dst, EFI)?;
    dst.sync("/")?;
    Ok(serial)
}

pub(crate) fn install(source: &str, target: &str, settings: &Settings) -> Result<u32, FsError> {
    let (from, src_ro) = settings::exact(source)?;
    let (to, dst_ro) = settings::exact(target)?;
    if dst_ro {
        return Err(FsError::ReadOnly);
    }
    if !src_ro {
        return Err(FsError::PermissionDenied);
    }
    if operations::same_volume(&from, &to)? {
        return Err(FsError::SameFile);
    }
    from.with(|src| {
        if !matches!(src.name(), "iso9660" | "fat32") {
            return Err(FsError::NotSupported);
        }
        to.with(|dst| populate(src.as_ref(), dst.as_mut(), settings))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memdisk::MemDisk;
    use core::net::Ipv4Addr;

    #[test]
    fn refuses_conflicts_before_mutation_and_preserves_other_files() {
        let disk = MemDisk::fat32();
        {
            let mut d = disk.0.lock().unwrap();
            d.image[66] = 0x29;
            d.image[67] = 7;
        }
        let mut dst = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
        let mut src = RamFs::new();
        src.mount().unwrap();
        src.mkdir("/EFI").unwrap();
        src.mkdir("/EFI/BOOT").unwrap();
        let mut elf = [0; 1000];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        src.create(KERNEL).unwrap().write(&elf).unwrap();
        let mut efi = [0; 128];
        efi[..2].copy_from_slice(b"MZ");
        src.create(EFI).unwrap().write(&efi).unwrap();
        let s = Settings::new("test-host", Ipv4Addr::new(10, 0, 2, 3)).unwrap();
        dst.create("/OTHER").unwrap().write(b"safe").unwrap();
        dst.mkdir("/EFI").unwrap();
        dst.mkdir("/EFI/BOOT").unwrap();
        dst.create(EFI).unwrap();
        let before = disk.snapshot();
        assert_eq!(populate(&src, &mut dst, &s), Err(FsError::AlreadyExists));
        assert_eq!(before, disk.snapshot());
        dst.remove(EFI).unwrap();
        assert_eq!(populate(&src, &mut dst, &s), Ok(7));
        let mut buf = [0; 4];
        dst.open("/OTHER").unwrap().read(&mut buf).unwrap();
        assert_eq!(&buf, b"safe");
        let before = disk.snapshot();
        assert_eq!(populate(&src, &mut dst, &s), Err(FsError::AlreadyExists));
        assert_eq!(before, disk.snapshot());
    }
}
