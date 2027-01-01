use super::*;
use crate::fs::{self, volume_lease::Scope};
use crate::memdisk::MemDisk;

fn entry(disk: &SharedDisk, offset: u64, sectors: u64) -> DiskEntry {
    DiskEntry {
        name: "lease-test".into(), kind: "partition", sectors, offset,
        fs_type: "fat32", driver: "test", model: String::new(), serial: String::new(),
        sector_size: disk.sector_size(), label: String::new(), disk: disk.clone(),
    }
}

#[test]
fn raw_and_format_share_admission_with_4kn_partitions() {
    let mgr = DiskManager::new();
    let media = MemDisk::fat32();
    {
        let mut state = media.0.lock().unwrap();
        state.sector_size = 4096;
        state.image.fill(0x42);
    }
    let disk = mgr.register_disk(1, 128, false, Box::new(media.clone())).unwrap();
    assert!(matches!(mgr.staging().register_disk(1, 128, false, Box::new(MemDisk::fat32())), Err(FsError::Busy)));
    let mut ro = disk.open_ro(0, 128).unwrap();
    assert_eq!(ro.write(0, &[0; 512]), Err(FsError::ReadOnly));
    assert_eq!(ro.flush(), Err(FsError::ReadOnly));
    assert!(matches!(disk.open_rw(8, 16), Err(FsError::Busy)));
    drop(ro);
    assert!(matches!(disk.open_rw(9, 16), Err(FsError::InvalidPath)));
    let mut rw = disk.open_rw(8, 16).unwrap();
    assert!(matches!(disk.open_ro(0, 128), Err(FsError::Busy)));
    assert!(matches!(disk.open(Scope::Format { start: 32, sectors: 8 }), Err(FsError::Busy)));
    let _disjoint = disk.open_ro(24, 8).unwrap();
    rw.write(8, &[0x21; 512]).unwrap();
    let mut buf = [0; 4096];
    rw.read_lba(1, &mut buf).unwrap();
    assert_eq!(&buf[..512], &[0x21; 512]);
    assert!(buf[512..].iter().all(|&byte| byte == 0x42));
    assert_eq!(rw.read_lba(2, &mut buf), Err(FsError::IoError));
    assert_eq!(rw.read_lba(u64::MAX, &mut buf), Err(FsError::IoError));
    assert_eq!(rw.write(15, &buf), Err(FsError::IoError));
    rw.flush().unwrap();
    rw.close().unwrap();
    assert_eq!(rw.read(0, &mut buf), Err(FsError::IoError));
    let state = media.0.lock().unwrap();
    assert_eq!((state.reads, state.writes, state.flushes), (1, 1, 1));
    assert_eq!(&state.image[8192..8704], &[0x21; 512]);
}

#[test]
fn fat32_close_flushes_and_invalidates_old_file_before_remount() {
    let mgr = DiskManager::new();
    let media = MemDisk::fat32();
    let disk = mgr.register_disk(1, 128, false, Box::new(media.clone())).unwrap();
    let entry = entry(&disk, 0, 128);
    let path = "/lease-fat32";
    fs::mount_entry(path, &entry, true, "auto").unwrap();
    fs::write_file("/lease-fat32/test", b"canary").unwrap();
    // Bypass the VFS pin here to exercise the lower-level lease invalidation.
    let mut old = fs::resolve_fs("/lease-fat32/test").unwrap().0
        .with(|driver| driver.open("/test")).unwrap();
    assert_eq!(fs::mount_entry("/lease-alias", &entry, true, "fat32"), Err(FsError::Busy));
    assert_eq!(fs::mount_entry("/lease-alias", &entry, false, "auto"), Err(FsError::Busy));
    let count = media.0.lock().unwrap().flushes;
    fs::vfs_unmount(path).unwrap();
    assert_eq!(media.0.lock().unwrap().flushes, count + 1);
    fs::mount_entry(path, &entry, true, "fat32").unwrap();
    assert_eq!(old.write(b"stale"), Err(FsError::IoError));
    assert_eq!(old.read(&mut [0; 6]), Err(FsError::IoError));
    assert_eq!(fs::read_file("/lease-fat32/test").unwrap(), b"canary");
    fs::vfs_unmount(path).unwrap();
}

#[test]
fn failed_write_flush_and_unflushed_disconnect_block_new_unknown_attachments() {
    for failure in 0..3 {
        let mut mgr = DiskManager::new();
        let media = MemDisk::fat32();
        let disk = mgr.register_disk(1, 128, true, Box::new(media.clone())).unwrap();
        mgr.track_usb(42, &disk);
        let stable = mgr.register_disk(2, 128, true, Box::new(MemDisk::fat32())).unwrap();
        let mut reader = disk.open_ro(16, 8).unwrap();
        let mut rw = disk.open_rw(0, 8).unwrap();
        match failure {
            0 => {
                media.0.lock().unwrap().fail_after_write = Some(3);
                assert_eq!(rw.write(3, &[0x42; 512]), Err(FsError::IoError));
            }
            1 => {
                rw.write(3, &[0x42; 512]).unwrap();
                media.0.lock().unwrap().fail_flush = Some(1);
                assert_eq!(rw.flush(), Err(FsError::IoError));
            }
            _ => rw.write(3, &[0x42; 512]).unwrap(),
        }
        assert_eq!(media.snapshot()[1536], 0x42);
        mgr.remove_disconnected_usb(|_| false);
        assert_eq!(reader.read(0, &mut [0; 512]), Err(FsError::IoError));
        assert!(matches!(mgr.staging().register_disk(3, 128, true, Box::new(media.clone())), Err(FsError::IoError)));
        assert!(stable.open_ro(0, 128).is_ok());
        assert_eq!(media.0.lock().unwrap().reads, 0);
    }
}

#[test]
fn revocation_during_backend_io_cannot_publish_completion_or_reconnect() {
    struct Unplug(Arc<Mutex<Option<SharedDisk>>>);
    impl DiskIo for Unplug {
        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), FsError> { unreachable!() }
        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), FsError> {
            let disk = self.0.lock().take().unwrap();
            // This callback executes while the ticket is pending. Acquiring
            // the same registry lock must succeed before the backend returns.
            assert!(disk.open_ro(8, 8).unwrap().read(0, &mut [0; 512]) == Err(FsError::Busy));
            disk.revoke();
            Ok(())
        }
    }
    let mgr = DiskManager::new();
    let hook = Arc::new(Mutex::new(None));
    let disk = mgr.register_disk(1, 128, true, Box::new(Unplug(hook.clone()))).unwrap();
    *hook.lock() = Some(disk.clone());
    let mut rw = disk.open_rw(0, 8).unwrap();
    assert_eq!(rw.write(0, &[0; 512]), Err(FsError::IoError));
    assert!(matches!(mgr.staging().register_disk(2, 128, true, Box::new(MemDisk::fat32())), Err(FsError::IoError)));
}

#[test]
fn usb_probe_failure_survives_staging_quarantine_and_disconnect() {
    let mut manager = DiskManager::new();
    let failure = UsbProbeFailure { stage: "partition table", error: FsError::InvalidPath };
    let mut pending = manager.staging();
    pending.record_usb_probe_failure(42, failure);
    assert!(manager.usb_probe_failure(42).is_none());
    manager.append_usb(&mut pending);
    assert_eq!(manager.usb_probe_failure(42), Some(failure));
    assert!(pending.usb_probe_failure(42).is_none());

    // Repeated probes update one retained status instead of growing history.
    let retry = UsbProbeFailure { stage: "read-only probe window", error: FsError::Busy };
    let mut pending = manager.staging();
    pending.record_usb_probe_failure(42, retry);
    manager.append_usb(&mut pending);
    assert_eq!(manager.usb_probe_failures.len(), 1);
    assert_eq!(manager.usb_probe_failure(42), Some(retry));
    manager.record_usb_probe_failure(43, failure);

    // A successful registration clears its previous failure, preserving peers.
    let mut pending = manager.staging();
    let disk = pending.register_disk(0x102a, 128, true, Box::new(MemDisk::fat32())).unwrap();
    pending.track_usb(42, &disk);
    manager.append_usb(&mut pending);
    assert!(manager.usb_probe_failure(42).is_none());
    assert_eq!(manager.usb_probe_failure(43), Some(failure));

    // Removing an unusable transport can mean quarantine. Keep the evidence
    // even after unplug, without describing this history as live inventory.
    manager.remove_disconnected_usb(|_| false);
    assert_eq!(manager.usb_probe_failure(43), Some(failure));
    assert_eq!(manager.usb_disk_name(42), None);
    assert_eq!(manager.usb_probe_failures.len(), 1);
}

#[test]
fn usb_probe_failure_history_is_bounded_and_snapshots_need_no_io() {
    let mut manager = DiskManager::new();
    let media = MemDisk::fat32();
    let _disk = manager.register_disk(1, 128, true, Box::new(media.clone())).unwrap();
    let failure = UsbProbeFailure { stage: "partition table", error: FsError::IoError };
    for connection in 0..65 {
        manager.record_usb_probe_failure(connection, failure);
    }
    assert_eq!(manager.usb_probe_failures().len(), 64);
    assert!(manager.usb_probe_failure(0).is_none());
    assert_eq!(manager.usb_probe_failures()[0].0, 1);
    let snapshot = manager.usb_probe_failures().to_vec();
    let mut pending = manager.staging();
    assert!(pending.usb_probe_failures().is_empty());
    pending.record_usb_probe_failure(1, UsbProbeFailure { stage: "read-only probe window", error: FsError::Busy });
    manager.append_usb(&mut pending);
    assert_eq!(manager.usb_probe_failures().len(), 64);
    assert_eq!(manager.usb_probe_failures().last().unwrap().0, 1);
    manager.record_usb_probe_failure(65, failure);
    assert!(manager.usb_probe_failure(2).is_none());
    assert_eq!(snapshot[0], (1, failure)); // Owned snapshot outlives mutations.
    let state = media.0.lock().unwrap();
    assert_eq!((state.reads, state.writes, state.flushes), (0, 0, 0));
}
