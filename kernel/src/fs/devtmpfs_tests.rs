use super::*;
use crate::fs::disk::SharedDisk;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

struct TestDisk {
    marker: u8,
    reads: Arc<AtomicUsize>,
}

impl DiskIo for TestDisk {
    fn sector_size(&self) -> usize { 4096 }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        // This fake serves 512-byte units despite reporting 4Kn.
        assert_eq!(buf.len() % SECTOR_SIZE, 0);
        assert!(sector + (buf.len() / SECTOR_SIZE) as u64 <= 16);
        assert!(crate::fs::get_disk_manager().try_lock().is_some());
        self.reads.fetch_add(1, Ordering::Relaxed);
        for (i, chunk) in buf.chunks_mut(SECTOR_SIZE).enumerate() {
            chunk.fill(self.marker + sector as u8 + i as u8);
        }
        Ok(())
    }

    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), FsError> {
        panic!("raw write reached the disk")
    }
}

fn register(name: &str, kind: &'static str, sectors: u64, offset: u64, disk: &SharedDisk) {
    crate::fs::get_disk_manager().lock().add_entry(DiskEntry {
        name: name.into(), kind, sectors, offset, fs_type: "unknown", driver: "test",
        model: String::new(), serial: String::new(), sector_size: 4096,
        label: String::new(), disk: disk.clone(),
    });
}

#[test]
fn dynamic_block_nodes_are_bounded_read_only_and_never_rebind() {
    const DISK: &str = "devtmpfs-test-disk";
    const PART: &str = "devtmpfs-test-disk1";
    let mut fs = DevTmpFs::new();
    fs.mount().unwrap();
    for name in CHAR_DEVICES {
        assert_eq!(fs.stat(name).unwrap().permissions.to_octal(), char_mode(name));
        assert!(fs.readdir("/").unwrap().iter().any(|e| e.name == name));
    }
    assert_eq!(fs.open("/null").unwrap().write(b"discard"), Ok(7));
    for name in ["random", "urandom"] {
        let mut device = fs.open(name).unwrap();
        assert_eq!(fs.stat(name).unwrap().permissions.to_octal(), 0o444);
        assert_eq!(device.write(b"seed"), Err(FsError::ReadOnly));
        assert_eq!(device.read(&mut []), Ok(0));
    }
    assert!(!fs.exists(DISK));
    assert!(matches!(fs.open(PART), Err(FsError::NotFound)));

    let reads = Arc::new(AtomicUsize::new(0));
    let old = crate::fs::get_disk_manager().lock().register_disk(0xF000, 16, false, Box::new(TestDisk { marker: 0, reads: reads.clone() })).unwrap();
    register(DISK, "disk", 16, 0, &old);
    register(PART, "partition", 8, 8, &old);
    let listing = fs.readdir("/").unwrap();
    for (name, size) in [(DISK, 8192), (PART, 4096)] {
        assert!(fs.exists(name));
        let entry = listing.iter().find(|e| e.name == name).unwrap();
        let stat = fs.stat(name).unwrap();
        assert_eq!((entry.file_type, entry.size, entry.permissions.to_octal()), (FileType::Device, size, 0o444));
        assert_eq!((stat.file_type, stat.size, stat.permissions.to_octal()), (FileType::Device, size, 0o444));
    }

    let mut disk = fs.open(&alloc::format!("/{DISK}")).unwrap();
    let mut part = fs.open(PART).unwrap();
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(part.size(), 4096);
    let mut buf = [0xff; 516];
    assert_eq!(disk.read(&mut buf[..1]), Ok(1));
    assert_eq!(buf[0], 0);
    assert_eq!(part.seek(SeekFrom::Start(511)), Ok(511));
    assert_eq!(part.read(&mut buf), Ok(516));
    assert_eq!(buf[0], 8);
    assert_eq!(&buf[1..513], &[9; 512]);
    assert_eq!(&buf[513..], &[10; 3]);
    assert_eq!(part.position(), 1027);
    assert_eq!(part.write(b"no"), Err(FsError::ReadOnly));
    assert_eq!(part.seek(SeekFrom::End(-1)), Ok(4095));
    buf.fill(0xff);
    assert_eq!(part.read(&mut buf), Ok(1));
    assert_eq!(&buf[..2], &[15, 0xff]);
    let io_count = reads.load(Ordering::Relaxed);
    assert_eq!(part.read(&mut buf), Ok(0));
    assert_eq!(part.seek(SeekFrom::Start(u64::MAX)), Ok(u64::MAX));
    assert_eq!(part.read(&mut buf), Ok(0));
    assert_eq!(part.seek(SeekFrom::Current(1)), Err(FsError::InvalidPath));
    assert_eq!(part.seek(SeekFrom::End(-4097)), Err(FsError::InvalidPath));
    assert_eq!(part.position(), u64::MAX);
    assert_eq!(reads.load(Ordering::Relaxed), io_count);

    crate::fs::get_disk_manager().lock().remove_device(&old);
    assert!(!fs.exists(DISK));
    assert!(matches!(fs.stat(PART), Err(FsError::NotFound)));
    assert!(fs.readdir("/").unwrap().iter().all(|e| e.name != DISK && e.name != PART));
    assert_eq!(part.seek(SeekFrom::Start(0)), Ok(0));
    assert_eq!(part.read(&mut buf), Err(FsError::IoError));

    let replacement_reads = Arc::new(AtomicUsize::new(0));
    let new = crate::fs::get_disk_manager().lock().register_disk(0xF000, 16, false, Box::new(TestDisk { marker: 32, reads: replacement_reads.clone() })).unwrap();
    register(DISK, "disk", 16, 0, &new);
    register(PART, "partition", 8, 8, &new);
    assert_eq!(part.read(&mut buf), Err(FsError::IoError));
    assert_eq!(disk.read(&mut buf), Err(FsError::IoError));
    assert_eq!(reads.load(Ordering::Relaxed), io_count);
    assert_eq!(replacement_reads.load(Ordering::Relaxed), 0);
    assert_eq!(fs.open(PART).unwrap().read(&mut buf), Ok(516));
    assert_eq!(buf[0], 40);
    crate::fs::get_disk_manager().lock().remove_device(&new);
}
