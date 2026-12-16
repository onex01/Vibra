use crate::{framebuffer::Console, fs, ls, memdisk::MemDisk, timer::rtc::DateTime, CANCEL_AFTER};

#[path = "../../kernel/src/fs/fat_timestamp.rs"]
mod fat_timestamp;

fn output(args: &[&str]) -> String {
    let mut console = Console::default();
    ls::run(args, &mut console);
    console.0
}

fn dos_date(year: u16, month: u16, day: u16) -> u16 {
    ((year - 1980) << 9) | (month << 5) | day
}

#[test]
fn fat_two_second_resolution_and_creation_hundredths() {
    let date = dos_date(2026, 12, 16);
    let time = (12 << 11) | (5 << 5) | 21;
    assert_eq!(fat_timestamp::decode(date, time, None), 1_797_422_742);
    assert_eq!(fat_timestamp::decode(date, time, Some(99)), 1_797_422_742);
    assert_eq!(fat_timestamp::decode(date, time, Some(100)), 1_797_422_743);
    assert_eq!(fat_timestamp::decode(date, time, Some(199)), 1_797_422_743);
    assert_eq!(fat_timestamp::decode(date, time, Some(200)), 0);
}

#[test]
fn fat_missing_invalid_and_leap_dates() {
    assert_eq!(fat_timestamp::decode(0, 0, None), 0);
    for date in [
        dos_date(2026, 0, 1),
        dos_date(2026, 13, 1),
        dos_date(2026, 1, 0),
        dos_date(2026, 2, 29),
        dos_date(2100, 2, 29),
        dos_date(2026, 4, 31),
    ] {
        assert_eq!(fat_timestamp::decode(date, 0, None), 0);
    }
    for time in [24 << 11, 60 << 5, 30, 31] {
        assert_eq!(fat_timestamp::decode(dos_date(2026, 1, 1), time, None), 0);
    }
    assert_eq!(
        fat_timestamp::decode(dos_date(1980, 1, 1), 0, None),
        315_532_800
    );
    assert_eq!(
        fat_timestamp::decode(dos_date(2000, 2, 29), 0, None),
        951_782_400
    );
    let last = fat_timestamp::decode(
        dos_date(2107, 12, 31),
        (23 << 11) | (59 << 5) | 29,
        Some(199),
    );
    assert_eq!(DateTime::from_unix(last).format(), "2107-12-31 23:59:59");
}

#[test]
fn ls_unknown_date_and_real_file_metadata() {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        let entry = &mut state.image[1024..1056];
        entry[..11].copy_from_slice(b"FILE    TXT");
        entry[28..32].copy_from_slice(&42u32.to_le_bytes());
    }
    let before = disk.snapshot();
    fs::mount_fat32("/ls-disk", Box::new(disk.clone())).unwrap();
    let listing = output(&["-la", "/ls-disk/"]);
    assert!(listing.contains("total 3\n"), "{listing}");
    assert!(
        listing.contains("    42                   ? FILE.TXT\n"),
        "{listing}"
    );
    assert!(listing.contains("? .\n"), "{listing}");
    assert!(listing.contains("? ..\n"), "{listing}");
    assert!(!listing.contains("Jan  1"));
    assert!(!listing.contains("1970"));

    let file = output(&["-l", "/ls-disk/FILE.TXT"]);
    assert!(
        file.contains("    42                   ? FILE.TXT\n"),
        "{file}"
    );
    assert!(!file.contains("total"));
    assert_eq!(disk.snapshot(), before);
}

#[test]
fn ls_missing_path_and_cancellation_are_visible() {
    assert!(output(&["-la", "/ls-nonexistent"])
        .contains("ls: /ls-nonexistent: File or directory not found"));
    CANCEL_AFTER.set(Some(0));
    assert!(output(&["-la"]).contains("Operation cancelled"));
}

/// A mounted filesystem with independent creation/modification times verifies
/// the command against the actual VFS contract, without assuming a live RTC.
struct MetadataFs;

impl fs::FileSystem for MetadataFs {
    fn name(&self) -> &str {
        "ls-metadata-test"
    }
    fn mount(&mut self) -> Result<(), fs::FsError> {
        Ok(())
    }
    fn unmount(&mut self) -> Result<(), fs::FsError> {
        Ok(())
    }
    fn open(&self, _: &str) -> Result<Box<dyn fs::File>, fs::FsError> {
        Err(fs::FsError::NotSupported)
    }
    fn create(&mut self, _: &str) -> Result<Box<dyn fs::File>, fs::FsError> {
        Err(fs::FsError::ReadOnly)
    }
    fn remove(&mut self, _: &str) -> Result<(), fs::FsError> {
        Err(fs::FsError::ReadOnly)
    }
    fn mkdir(&mut self, _: &str) -> Result<(), fs::FsError> {
        Err(fs::FsError::ReadOnly)
    }
    fn rmdir(&mut self, _: &str) -> Result<(), fs::FsError> {
        Err(fs::FsError::ReadOnly)
    }
    fn exists(&self, _: &str) -> bool {
        true
    }
    fn readdir(&mut self, path: &str) -> Result<Vec<fs::DirEntry>, fs::FsError> {
        if path != "/" {
            return Err(fs::FsError::NotADirectory);
        }
        Ok(["known", "unknown", "unreadable"]
            .map(|name| fs::DirEntry {
                name: name.into(),
                file_type: fs::FileType::File,
                permissions: fs::Permissions::new(0o444),
                size: 1,
                uid: 0,
                gid: 0,
            })
            .into())
    }
    fn stat(&self, path: &str) -> Result<fs::FileMetadata, fs::FsError> {
        if path == "/unreadable" {
            return Err(fs::FsError::IoError);
        }
        Ok(fs::FileMetadata {
            name: path.into(),
            file_type: if path == "/" {
                fs::FileType::Directory
            } else {
                fs::FileType::File
            },
            permissions: fs::Permissions::new(0o640),
            size: 42,
            uid: 1000,
            gid: 100,
            created: 1_000_000_000,
            modified: if path == "/unknown" { 0 } else { 1_797_422_743 },
        })
    }
}

#[test]
fn ls_uses_modified_not_created_and_stat_ownership_size_permissions() {
    fs::mount_fs("/ls-meta", Box::new(MetadataFs), true).unwrap();
    let text = output(&["-la", "/ls-meta/./"]);
    assert!(
        text.contains("-rw-r----- ? 1000 100    42 2026-12-16 12:05:43 known\n"),
        "{text}"
    );
    assert!(text.contains("2026-12-16 12:05:43 .\n"), "{text}");
    assert!(
        text.contains("    42                   ? unknown\n"),
        "{text}"
    );
    assert!(
        text.contains("-r--r--r-- ? root root     1                   ? unreadable\n"),
        "{text}"
    );
    assert!(
        !text.contains("2001"),
        "must not substitute creation time: {text}"
    );
    let file = output(&["-l", "/ls-meta/known"]);
    assert!(file.contains("2026-12-16 12:05:43 known\n"));
}
