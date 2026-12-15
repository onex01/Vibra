use crate::{framebuffer::Console, fs::*, memdisk::MemDisk, mv, touch, CANCEL_AFTER};

fn ramfs() -> Box<RamFs> {
    let mut fs = RamFs::new();
    fs.mount().unwrap();
    Box::new(fs)
}

#[test]
fn longest_mount_on_component_boundary() {
    let mut table = mount::MountTable::new();
    for path in ["/mnt/subdir", "/", "/mnt"] {
        table.mount_rw(path, ramfs()).unwrap();
    }
    for (path, idx, local) in [
        ("/", 1, "/"),
        ("/tmp", 1, "/tmp"),
        ("/tmp/a", 1, "/tmp/a"),
        ("/mnt", 2, "/"),
        ("/mnt/file", 2, "/file"),
        ("/mnt2/file", 1, "/mnt2/file"),
        ("/mnt/subdir/file", 0, "/file"),
        ("/mnt/../tmp//./a", 1, "/tmp/a"),
    ] {
        assert_eq!(table.find_fs(path), Some((idx, local.into())), "{path}");
    }
}

// Все тесты с глобальной таблицей используют собственные точки монтирования.
#[test]
fn copy_to_relative_alias_keeps_contents() {
    mount_fs("/copy", ramfs(), false).unwrap();
    set_current_dir("/copy");
    write_file("note", b"vibra").unwrap();
    let result = copy_file("note", "/copy/./note");
    set_current_dir("/");
    assert_eq!(read_file("/copy/note").unwrap(), b"vibra");
    assert!(result.is_err());
}

#[test]
fn repeated_move_does_not_delete_target() {
    mount_fs("/move", ramfs(), false).unwrap();
    write_file("/move/old", b"vibra").unwrap();
    let args = ["/move/old", "/move/new"];
    let mut console = Console::default();
    mv::run(&args, &mut console);
    assert_eq!(read_file(args[0]), Err(FsError::NotFound));
    mv::run(&args, &mut console);
    assert_eq!(read_file(args[1]).unwrap(), b"vibra");
    assert!(console.0.contains("not found"));
}

#[test]
fn touch_preserves_fat_file() {
    mount_fat32_rw("/touch", Box::new(MemDisk::fat32())).unwrap();
    write_file("/touch/abc.txt", b"vibra").unwrap();
    let mut console = Console::default();
    touch::run(&["/touch/ABC.TXT"], &mut console);
    assert_eq!(read_file("/touch/abc.txt").unwrap(), b"vibra");
    assert!(!console.0.contains("Error"));
}

#[test]
fn fat_alias_is_not_a_copy_destination() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/case", Box::new(disk.clone())).unwrap();
    write_file("/case/a.txt", b"vibra").unwrap();
    let before = disk.snapshot();
    assert!(copy_file("/case/a.txt", "/case/A.TXT").is_err());
    assert!(disk.snapshot() == before);
}

#[test]
fn cancelled_copy_preserves_existing_target() {
    mount_fs("/cancel", ramfs(), false).unwrap();
    mount_fat32_rw("/fat", Box::new(MemDisk::fat32())).unwrap();
    write_file("/cancel/src", &[42; 32768]).unwrap();
    write_file("/fat/dst", b"original").unwrap();
    CANCEL_AFTER.set(Some(1));
    assert!(copy_file("/cancel/src", "/fat/dst").is_err());
    assert!(read_file("/fat/dst").unwrap() == b"original");
}

#[test]
fn failed_save_preserves_old_chain() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/save", Box::new(disk.clone())).unwrap();
    write_file("/save/note", b"old").unwrap();
    disk.0.lock().unwrap().fail_write = Some(4);
    assert!(write_file("/save/note", &[42; 1024]).is_err());
    assert_eq!(read_file("/save/note").unwrap(), b"old");
}

#[test]
fn full_volume_keeps_destination_and_reclaims_pending_clusters() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/full", Box::new(disk.clone())).unwrap();
    write_file("/full/file", b"original").unwrap();
    let before = disk.snapshot();
    assert_eq!(
        write_file("/full/file", &[1; 65536]),
        Err(FsError::DiskFull)
    );
    assert_eq!(read_file("/full/file").unwrap(), b"original");
    assert!(disk.snapshot()[512..1536] == before[512..1536]);
}

#[test]
fn failed_directory_write_keeps_both_files() {
    let disk = MemDisk::fat32();
    mount_fs("/src", ramfs(), false).unwrap();
    mount_fat32_rw("/dst", Box::new(disk.clone())).unwrap();
    write_file("/src/file", b"new").unwrap();
    write_file("/dst/file", b"old").unwrap();
    disk.0.lock().unwrap().fail_write = Some(2);
    assert_eq!(move_file("/src/file", "/dst/file"), Err(FsError::IoError));
    assert_eq!(read_file("/src/file").unwrap(), b"new");
    assert_eq!(read_file("/dst/file").unwrap(), b"old");
    disk.0.lock().unwrap().fail_write = None;
    move_file("/src/file", "/dst/file").unwrap();
    assert_eq!(read_file("/src/file"), Err(FsError::NotFound));
    assert_eq!(read_file("/dst/file").unwrap(), b"new");
}

#[test]
fn two_windows_on_one_partition() {
    let disk = MemDisk::fat32();
    let shared = disk::SharedDisk::new(Box::new(disk.clone()));
    for path in ["/first", "/second"] {
        let window = partition::PartitionDisk::new(shared.clone(), 0, 128);
        mount_fat32_rw(path, Box::new(window)).unwrap();
    }
    write_file("/first/note", b"vibra").unwrap();
    let before = disk.snapshot();
    assert_eq!(
        copy_file("/first/note", "/second/NOTE"),
        Err(FsError::SameFile)
    );
    assert_eq!(
        move_file("/first/note", "/second/NOTE"),
        Err(FsError::SameFile)
    );
    assert!(disk.snapshot() == before);
    move_file("/first/note", "/second/new").unwrap();
    assert_eq!(read_file("/first/new").unwrap(), b"vibra");
}

#[test]
fn partition_lba_keeps_4kn_units_and_window_bounds() {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        state.sector_size = 4096;
        state.image[16 * 512] = 0x42;
        state.read_only = true;
    }
    let shared = disk::SharedDisk::new(Box::new(disk.clone()));
    let mut window = partition::PartitionDisk::new(shared, 8, 16);
    let mut buf = [0; 4096];
    window.read_lba(1, &mut buf).unwrap();
    assert_eq!(buf[0], 0x42);
    assert_eq!(window.read_lba(2, &mut buf), Err(FsError::IoError));
    assert_eq!(window.read_lba(u64::MAX, &mut buf), Err(FsError::IoError));
    assert_eq!(window.write(0, &buf), Err(FsError::ReadOnly));
    assert_eq!(mount_fat32_rw("/protected", Box::new(window)), Err(FsError::ReadOnly));
    let state = disk.0.lock().unwrap();
    assert_eq!((state.reads, state.writes), (1, 0));
}

#[test]
fn reentrant_disk_access_returns_busy_then_recovers() {
    use std::sync::{Arc, Mutex};
    struct Reentrant(Arc<Mutex<Option<disk::SharedDisk>>>);
    impl DiskIo for Reentrant {
        fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
            let nested = self.0.lock().unwrap().take();
            if let Some(mut other) = nested {
                return other.read(sector, buf);
            }
            buf.fill(42);
            Ok(())
        }
    }
    let nested = Arc::new(Mutex::new(None));
    let mut disk = disk::SharedDisk::new(Box::new(Reentrant(nested.clone())));
    *nested.lock().unwrap() = Some(disk.clone());
    let mut buf = [0; 512];
    assert_eq!(disk.read(0, &mut buf), Err(FsError::Busy));
    disk.read(0, &mut buf).unwrap();
    assert_eq!(buf[0], 42);
}

#[test]
fn mounted_not_found_does_not_fall_back() {
    let mut root = ramfs();
    root.mkdir("/covered").unwrap();
    root.create("/covered/private")
        .unwrap()
        .write(b"hidden")
        .unwrap();
    mount_fs("/", root, false).unwrap();
    mount_fs("/covered", ramfs(), false).unwrap();
    assert_eq!(read_file("/covered/private"), Err(FsError::NotFound));
    assert_eq!(remove_entry("/covered/private"), Err(FsError::NotFound));
    vfs_unmount("/covered").unwrap();
    assert_eq!(read_file("/covered/private").unwrap(), b"hidden");
    assert!(!dir_exists("/covered/private"));
    assert_eq!(vfs_unmount("/covered/.."), Err(FsError::PermissionDenied));
}
