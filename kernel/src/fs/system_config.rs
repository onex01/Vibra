//! Explicit consumers for mount and local account metadata configuration.
//! Reading these files never mounts a disk or changes an account.
use super::{File, FileSystem, FsError};
use alloc::{string::String, vec::Vec};

pub(crate) const FSTAB: &str = "/etc/fstab";
pub(crate) const PASSWD: &str = "/etc/passwd";
pub(crate) const LIMIT: usize = 4096;
const MAX_ENTRIES: usize = 32;
pub(crate) const DEFAULT_FSTAB: &str = "# Apply explicitly with config mounts. No automatic mounts at boot.\n# device mountpoint filesystem [ro|rw]\n# Omitted mode is ro. Disk rw requires explicit fat32 and rw.\n# Create the mountpoint directory first.\n# LABEL=DATA /mnt/data fat32 ro\n# none /mnt/scratch ramfs\n";
pub(crate) const DEFAULT_PASSWD: &str = "# Apply metadata with config users. Existing account names, UID and GID stay fixed.\n# Password fields must remain x. This file does not configure authentication.\nroot:x:0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:user:/home/user:/bin/sh\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    pub device: String,
    pub path: String,
    pub kind: String,
    pub write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub description: String,
    pub home: String,
    pub shell: String,
}

fn text(bytes: &[u8]) -> Result<&str, FsError> {
    if bytes.len() > LIMIT { return Err(FsError::ResourceLimit); }
    if bytes.iter().any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t')) {
        return Err(FsError::InvalidPath);
    }
    core::str::from_utf8(bytes).map_err(|_| FsError::InvalidPath)
}

fn canonical_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 255
        && path.chars().all(|c| !c.is_control() && !c.is_whitespace())
        && super::resolve_path("/", path) == path
}

fn device_name(value: &str) -> bool {
    if let Some(label) = value.strip_prefix("LABEL=") {
        return !label.is_empty() && label.len() <= 36
            && label.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c));
    }
    !value.is_empty() && value.len() <= 32
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && value.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Three columns use read-only mode. Only a literal fat32 rw enables disk writes.
pub(crate) fn parse_mounts(bytes: &[u8]) -> Result<Vec<Mount>, FsError> {
    let mut result: Vec<Mount> = Vec::new();
    for line in text(bytes)?.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() { continue; }
        if result.len() == MAX_ENTRIES { return Err(FsError::ResourceLimit); }
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let (device, path, kind, mode) = match fields.as_slice() {
            [device, path, kind] => (*device, *path, *kind, "ro"),
            [device, path, kind, mode] => (*device, *path, *kind, *mode),
            _ => return Err(FsError::InvalidPath),
        };
        if !canonical_path(path) || path == "/" || !matches!(mode, "ro" | "rw") {
            return Err(FsError::InvalidPath);
        }
        if !matches!(kind, "auto" | "fat32" | "ext" | "ext2" | "ext3" | "ext4" | "ntfs" | "btrfs" | "exfat" | "iso9660" | "ramfs") {
            return Err(FsError::NotSupported);
        }
        let write = mode == "rw";
        if write && kind != "fat32" { return Err(FsError::ReadOnly); }
        let device = device.strip_prefix("/dev/").unwrap_or(device);
        if (kind == "ramfs" && device != "none") || (kind != "ramfs" && (!device_name(device) || device == "none")) {
            return Err(FsError::InvalidPath);
        }
        if result.iter().any(|entry| entry.path == path || path_below(&entry.path, path) || path_below(path, &entry.path)
            || (device != "none" && entry.device == device)) {
            return Err(FsError::AlreadyExists);
        }
        result.push(Mount { device: device.into(), path: path.into(), kind: kind.into(), write });
    }
    Ok(result)
}

fn path_below(parent: &str, child: &str) -> bool {
    child.strip_prefix(parent).is_some_and(|suffix| suffix.starts_with('/'))
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 32
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// Account identity is checked again against the live table before applying.
pub(crate) fn parse_accounts(bytes: &[u8]) -> Result<Vec<Account>, FsError> {
    let mut result: Vec<Account> = Vec::new();
    for line in text(bytes)?.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if result.len() == MAX_ENTRIES { return Err(FsError::ResourceLimit); }
        let fields: Vec<_> = line.split(':').collect();
        let [name, marker, uid, gid, description, home, shell] = fields.as_slice() else {
            return Err(FsError::InvalidPath);
        };
        let number = |n: &str| -> Result<u32, FsError> {
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) { return Err(FsError::InvalidPath); }
            n.parse().map_err(|_| FsError::InvalidPath)
        };
        let (uid, gid) = (number(uid)?, number(gid)?);
        if !identifier(name) || !matches!(*name, "root" | "user")
            || *marker != "x" || description.len() > 128
            || description.chars().any(char::is_control)
            || !canonical_path(home) || !canonical_path(shell)
            || (uid == 0) != (*name == "root") || (gid == 0) != (*name == "root")
            || (*name == "user" && (uid != 1000 || gid != 1000))
        { return Err(FsError::InvalidPath); }
        if result.iter().any(|account| account.name == *name || account.uid == uid || account.gid == gid) {
            return Err(FsError::AlreadyExists);
        }
        result.push(Account { name: (*name).into(), uid, gid, description: (*description).into(), home: (*home).into(), shell: (*shell).into() });
    }
    if !result.iter().any(|account| account.name == "root") || !result.iter().any(|account| account.name == "user") {
        return Err(FsError::InvalidPath);
    }
    Ok(result)
}

fn create_default(fs: &mut dyn FileSystem, path: &str, bytes: &[u8]) -> Result<(), FsError> {
    match fs.stat(path) {
        Ok(_) => return Ok(()),
        Err(FsError::NotFound) => {},
        Err(error) => return Err(error),
    }
    let pending = fs.stage(path, false)?;
    super::operations::publish(pending, |file| super::operations::write_all(file, bytes))
}

pub(crate) fn initialize(fs: &mut dyn FileSystem) -> Result<(), FsError> {
    match fs.stat("/etc") {
        Ok(meta) if meta.file_type == super::FileType::Directory => {},
        Ok(_) => return Err(FsError::NotADirectory),
        Err(FsError::NotFound) => fs.mkdir("/etc")?,
        Err(error) => return Err(error),
    }
    create_default(fs, FSTAB, DEFAULT_FSTAB.as_bytes())?;
    create_default(fs, PASSWD, DEFAULT_PASSWD.as_bytes())
}

pub(crate) fn validate(path: &str, bytes: &[u8]) -> Result<(), FsError> {
    match path {
        FSTAB => parse_mounts(bytes).map(|_| ()),
        PASSWD => parse_accounts(bytes).map(|_| ()),
        _ => Err(FsError::NotSupported),
    }
}

fn read(mut file: alloc::boxed::Box<dyn File>) -> Result<Vec<u8>, FsError> {
    let len = file.size();
    if len > LIMIT { return Err(FsError::ResourceLimit); }
    let mut bytes = alloc::vec![0; len];
    let mut offset = 0;
    while offset < len {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let count = file.read(&mut bytes[offset..])?;
        if count == 0 || count > len - offset { return Err(FsError::IoError); }
        offset += count;
    }
    file.close()?;
    Ok(bytes)
}

pub(crate) fn check_files() -> Result<(), FsError> {
    for path in [FSTAB, PASSWD] { validate(path, &read(super::vfs_open(path)?)?)?; }
    Ok(())
}

/// Validate all syntax and resolve every device before the first mount.
/// A later transport failure leaves earlier successful mounts in place.
pub(crate) fn apply_mounts() -> Result<usize, FsError> {
    let entries = parse_mounts(&read(super::vfs_open(FSTAB)?)?)?;
    let mut resolved: Vec<Option<super::disk_manager::DiskEntry>> = Vec::new();
    for item in &entries {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        if super::is_mounted(&item.path) { return Err(FsError::AlreadyExists); }
        if super::vfs_stat(&item.path)?.file_type != super::FileType::Directory { return Err(FsError::NotADirectory); }
        let entry = if item.kind == "ramfs" { None } else {
            let mgr = super::get_disk_manager().lock();
            let entry = select_device(mgr.entries(), &item.device)?;
            if resolved.iter().flatten().any(|previous| previous.disk.same_device(&entry.disk)
                && previous.offset == entry.offset && previous.sectors == entry.sectors) {
                return Err(FsError::AlreadyExists);
            }
            Some(entry)
        };
        resolved.push(entry);
    }
    let mut count = 0;
    for (item, entry) in entries.iter().zip(resolved) {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        if let Some(entry) = entry {
            super::mount_entry(&item.path, &entry, item.write, &item.kind)?;
        } else {
            let mut ram = super::RamFs::new();
            ram.mount()?;
            super::mount_fs(&item.path, alloc::boxed::Box::new(ram), false)?;
        }
        count += 1;
    }
    Ok(count)
}

#[cfg(not(test))]
pub(crate) fn apply_users() -> Result<usize, FsError> {
    let entries = parse_accounts(&read(super::vfs_open(PASSWD)?)?)?;
    crate::users::replace_metadata(&entries).map_err(|_| FsError::PermissionDenied)?;
    Ok(entries.len())
}

fn select_device(entries: &[super::disk_manager::DiskEntry], name: &str) -> Result<super::disk_manager::DiskEntry, FsError> {
    let mut selected = entries.iter().filter(|entry| match name.strip_prefix("LABEL=") {
        Some(label) => !entry.label.is_empty() && entry.label.eq_ignore_ascii_case(label),
        None => entry.name == name,
    });
    let entry = selected.next().ok_or(FsError::NotFound)?;
    if selected.next().is_some() { return Err(FsError::Busy); }
    Ok(entry.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mounts_are_bounded_explicit_and_fat32_rw_only() {
        assert!(parse_mounts(DEFAULT_FSTAB.as_bytes()).unwrap().is_empty());
        let mounts = parse_mounts(b"LABEL=DATA /mnt/data fat32\n/dev/sdb2 /mnt/write fat32 rw # explicit\nnone /mnt/ram ramfs\n").unwrap();
        assert!(!mounts[0].write && mounts[1].write && !mounts[2].write);
        assert_eq!(mounts[1].device, "sdb2");
        for bad in ["sda1 /mnt/a auto rw", "sda1 /mnt/a ext4 rw", "none /mnt/a ramfs rw", "sda1 /mnt/a fat32 defaults", "sda1 / fat32 ro", "sda1 /mnt/../a fat32 ro", "sda1 relative fat32 ro", "0 /mnt/a fat32 ro", "sda1 /mnt/a fat32 ro\nsdb1 /mnt/a fat32 ro", "sda1 /mnt/a fat32 ro\nsda1 /mnt/b fat32 ro"] {
            assert!(parse_mounts(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(parse_mounts(b"sda1 /mnt/a fat32 ro\nsdb1 /mnt/a/child fat32 ro").is_err());
        assert!(parse_mounts(b"sda1 /mnt/a/child fat32 ro\nsdb1 /mnt/a fat32 ro").is_err());
        assert!(parse_mounts(b"none /mnt/a ramfs\nnone /mnt/ab ramfs").is_ok());
        assert_eq!(parse_mounts(&alloc::vec![b' '; LIMIT + 1]), Err(FsError::ResourceLimit));
    }
    #[test]
    fn passwd_checks_identity_unique_fields_and_paths() {
        let accounts = parse_accounts(DEFAULT_PASSWD.as_bytes()).unwrap();
        assert_eq!(accounts[0].name, "root");
        assert_eq!(accounts[1].home, "/home/user");
        for bad in ["root:x:0:0:root:/home/root:/bin/sh\n", "root:x:0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:user:../home:/bin/sh", "root::0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:user:/home/user:/bin/sh", "admin:x:0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:user:/home/user:/bin/sh", "root:x:0:0:root:/home/root:/bin/sh\nuser:x:1001:1001:user:/home/user:/bin/sh"] {
            assert!(parse_accounts(bad.as_bytes()).is_err(), "{bad}");
        }
        let duplicate = alloc::format!("{DEFAULT_PASSWD}root:x:0:0:duplicate:/home/root:/bin/sh\n");
        assert_eq!(parse_accounts(duplicate.as_bytes()), Err(FsError::AlreadyExists));
        let unsupported = alloc::format!("{DEFAULT_PASSWD}guest:x:1001:1001:Guest:/home/guest:/bin/sh\n");
        assert_eq!(parse_accounts(unsupported.as_bytes()), Err(FsError::InvalidPath));
    }
    #[test]
    fn initialization_creates_real_files_and_preserves_edits() {
        let mut fs = super::super::RamFs::new();
        fs.mount().unwrap();
        initialize(&mut fs).unwrap();
        let mut custom = fs.create("/etc/custom").unwrap(); custom.write(b"keep").unwrap(); custom.close().unwrap();
        initialize(&mut fs).unwrap();
        validate(FSTAB, &read(fs.open(FSTAB).unwrap()).unwrap()).unwrap();
        validate(PASSWD, &read(fs.open(PASSWD).unwrap()).unwrap()).unwrap();
        assert_eq!(read(fs.open("/etc/custom").unwrap()).unwrap(), b"keep");
        fs.write_data(FSTAB, b"# edited\n").unwrap();
        initialize(&mut fs).unwrap();
        assert_eq!(read(fs.open(FSTAB).unwrap()).unwrap(), b"# edited\n");
        let mut broken = super::super::RamFs::new(); broken.mount().unwrap();
        broken.create("/etc").unwrap().close().unwrap();
        assert_eq!(initialize(&mut broken), Err(FsError::NotADirectory));
    }
    #[test]
    fn ambiguous_labels_are_rejected_before_mounting() {
        use super::super::{disk_manager::DiskEntry, DiskManager};
        let mgr = DiskManager::new();
        let disk = crate::memdisk::MemDisk::fat32();
        let shared = mgr.register_disk(1234, 128, false, alloc::boxed::Box::new(disk)).unwrap();
        let first = DiskEntry { name: "sda1".into(), kind: "partition", sectors: 128, offset: 0, fs_type: "fat32",
            driver: "test", model: String::new(), serial: String::new(), sector_size: 512, label: "DATA".into(), disk: shared };
        let mut second = first.clone(); second.name = "sdb1".into(); second.label = "data".into();
        assert_eq!(select_device(&[first.clone(), second.clone()], "LABEL=Data").err(), Some(FsError::Busy));
        assert_eq!(select_device(&[first.clone(), second], "sda1").unwrap().name, "sda1");
        assert_eq!(select_device(&[first], "missing").err(), Some(FsError::NotFound));
    }
}
