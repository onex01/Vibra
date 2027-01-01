#[path = "../../kernel/src/fs/disk.rs"]
pub mod disk;
#[path = "../../kernel/src/fs/slot.rs"]
mod slot;
#[path = "../../kernel/src/fs/volume_lease.rs"]
mod volume_lease;

pub mod vfs {
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum FsError {
        IoError, NotSupported, InvalidPath, ReadOnly, UsbCacheRejected(u8), Busy, ResourceLimit,
    }
}
use vfs::FsError;

use crate::drivers::usb::{storage::UsbDisk, xhci::StorageInfo, BotModel, UsbHost, BOT};
use disk::{DiskIo, Registry, SharedDisk};

fn register(table: &Registry, connection: u64, slot: u8) -> Result<SharedDisk, FsError> {
    configure(|model| model.commands.clear());
    let (_, info) = UsbDisk::new(&StorageInfo {
        connection, host: UsbHost::Xhci, controller: 0, slot, port: slot,
        vendor: 0, product: 0, max_transfer: 512, speed: 3, max_burst: 0,
    }).unwrap();
    SharedDisk::register(table.clone(), u64::from(slot), info.sectors, true, info.open())
}

fn setup() -> (Registry, SharedDisk) {
    BOT.with(|state| {
        let mut model = BotModel::default();
        model.last_lba = 127;
        *state.borrow_mut() = Some(model);
    });
    let table = Registry::default();
    let disk = register(&table, 42, 1).unwrap();
    (table, disk)
}

fn configure(f: impl FnOnce(&mut BotModel)) {
    BOT.with(|state| f(state.borrow_mut().as_mut().unwrap()));
}

fn reject_cache(asc: u8, deferred: bool) {
    configure(|model| {
        model.attention_on = Some(0x35);
        model.sense = Some([5, asc, 0]);
        model.deferred_sense = deferred;
        model.reject_cache_10 = asc == 0x24 && !deferred;
        model.reject_cache_16 = !deferred;
        model.cache_16_sense = Some([5, 0x20, 0]);
    });
}

#[test]
fn clean_usb_cache_rejection_preserves_ro_and_admits_new_usb_devices() {
    for asc in [0x24, 0x20] {
        let (table, disk) = setup();
        let mut other_volume = disk.open_ro(32, 32).unwrap();
        let mut rw = disk.open_rw(0, 32).unwrap();
        reject_cache(asc, false);
        let rejected_asc = if asc == 0x24 { 0x20 } else { asc };
        let rejected = Err(FsError::UsbCacheRejected(rejected_asc));
        assert_eq!(rw.flush(), rejected);
        assert_eq!(rw.flush(), rejected);
        assert_eq!(rw.write(0, &[42; 512]), rejected);
        rw.close().unwrap();

        assert!(!other_volume.is_unavailable_usb());
        other_volume.read(0, &mut [0; 512]).unwrap();
        disk.open_ro(0, 32).unwrap().read(0, &mut [0; 512]).unwrap();
        configure(|model| {
            let mut expected = vec![0, 0x12, 0x25, 0x35, 3];
            expected.extend([0x91, 3]);
            expected.extend([0x28, 0x28]);
            assert_eq!(model.commands, expected); // no WRITE or repeated barrier
        });

        let another = register(&table, 43, 2).unwrap();
        configure(|model| {
            model.reject_cache_10 = false;
            model.reject_cache_16 = false;
            model.attention_on = None;
        });
        another.open_rw(0, 32).unwrap().flush().unwrap();
        disk.revoke();
        let replacement = register(&table, 44, 1).unwrap();
        let mut writable = replacement.open_rw(0, 32).unwrap();
        writable.write(0, &[7; 512]).unwrap();
        writable.flush().unwrap();
        writable.close().unwrap();
    }
}

#[test]
fn usb_cache_rejection_with_unflushed_write_on_another_volume_quarantines() {
    let (table, disk) = setup();
    let mut writer = disk.open_rw(0, 32).unwrap();
    writer.write(0, &[42; 512]).unwrap();
    let mut barrier = disk.open_rw(32, 32).unwrap();
    reject_cache(0x24, false);
    assert_eq!(barrier.flush(), Err(FsError::UsbCacheRejected(0x20)));
    assert_quarantined(&table, &disk, &mut writer);
}

#[test]
fn uncertain_usb_flushes_and_writes_still_quarantine() {
    for failure in ["flush timeout", "deferred sense", "write timeout"] {
        let (table, disk) = setup();
        let mut rw = disk.open_rw(0, 32).unwrap();
        let result = match failure {
            "flush timeout" => {
                configure(|model| model.timeout_on_csw = Some(0x35));
                rw.flush()
            }
            "deferred sense" => {
                reject_cache(0x24, true);
                rw.flush()
            }
            "write timeout" => {
                configure(|model| model.timeout_on_csw = Some(0x2a));
                rw.write(0, &[42; 512])
            }
            _ => unreachable!(),
        };
        assert_eq!(result, Err(FsError::IoError), "{failure}");
        assert_quarantined(&table, &disk, &mut rw);
    }
}

fn assert_quarantined(table: &Registry, disk: &SharedDisk, window: &mut impl DiskIo) {
    assert!(window.is_unavailable_usb());
    assert_eq!(window.read(0, &mut [0; 512]), Err(FsError::IoError));
    assert!(matches!(disk.open_ro(0, 32), Err(FsError::IoError)));
    assert!(matches!(register(table, 43, 2), Err(FsError::IoError)));
}
