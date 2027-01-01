use crate::{fs::{FileSystem, SeekFrom, vibrafs::{self, VibraFs}}, memdisk::MemDisk};

fn formatted_disk() -> MemDisk {
    let disk = MemDisk::fat32();
    let mut handle = disk.clone();
    vibrafs::format(&mut handle).unwrap();
    disk
}

#[test]
fn staged_create_replace_remove_and_remount() {
    let disk = formatted_disk();
    let mut fs = VibraFs::new(Box::new(disk.clone())).unwrap();
    fs.mount().unwrap();
    let mut write = fs.stage("/hello", false).unwrap();
    write.write(b"persistent contents").unwrap();
    write.commit().unwrap();
    assert_eq!(fs.open("hello").unwrap().size(), 19);

    let mut replace = fs.stage("hello", true).unwrap();
    replace.write(b"new data").unwrap();
    replace.commit().unwrap();
    let mut file = fs.open("hello").unwrap();
    let mut bytes = [0; 8];
    assert_eq!(file.read(&mut bytes).unwrap(), 8);
    assert_eq!(&bytes, b"new data");
    file.seek(SeekFrom::Start(0)).unwrap();

    let mut remounted = VibraFs::new(Box::new(disk.clone())).unwrap();
    remounted.mount().unwrap();
    assert!(remounted.exists("hello"));
    remounted.remove("hello").unwrap();
    assert!(!remounted.exists("hello"));
}

#[test]
fn failed_root_publication_keeps_previous_root_mountable() {
    let disk = formatted_disk();
    let fs = VibraFs::new(Box::new(disk.clone())).unwrap();
    let mut write = fs.stage("old", false).unwrap();
    write.write(b"stable").unwrap();
    write.commit().unwrap();
    disk.0.lock().unwrap().fail_write = Some(1);
    let mut write = fs.stage("new", false).unwrap();
    write.write(b"interrupted").unwrap();
    assert!(write.commit().is_err());
    disk.0.lock().unwrap().fail_write = None;
    assert!(matches!(fs.stage("retry", false), Err(crate::fs::FsError::IoError)));
    let recovered = VibraFs::new(Box::new(disk)).unwrap();
    assert!(recovered.exists("old"));
}

#[test]
fn recovers_durable_root_when_superblock_switch_fails() {
    let disk = formatted_disk();
    let fs = VibraFs::new(Box::new(disk.clone())).unwrap();
    let mut write = fs.stage("durable", false).unwrap();
    write.write(b"committed root").unwrap();
    disk.0.lock().unwrap().fail_write = Some(0);
    assert!(write.commit().is_err());
    disk.0.lock().unwrap().fail_write = None;

    let recovered = VibraFs::new(Box::new(disk)).unwrap();
    assert!(recovered.exists("durable"));
}

#[test]
fn rejects_allocation_if_either_root_copy_is_corrupt() {
    let disk = formatted_disk();
    let fs = VibraFs::new(Box::new(disk.clone())).unwrap();
    let mut write = fs.stage("first", false).unwrap();
    write.write(b"data").unwrap();
    write.commit().unwrap();
    disk.0.lock().unwrap().image[5 * 512] = 0;

    let mut next = fs.stage("second", false).unwrap();
    next.write(b"must not overwrite extents").unwrap();
    assert_eq!(next.commit(), Err(crate::fs::FsError::InvalidPath));
}

#[test]
fn formatter_refuses_existing_volume_and_read_only_disk() {
    let disk = formatted_disk();
    let mut handle = disk.clone();
    assert_eq!(vibrafs::format(&mut handle), Err(crate::fs::FsError::AlreadyExists));
    let read_only = MemDisk::fat32();
    read_only.0.lock().unwrap().read_only = true;
    assert_eq!(vibrafs::format(&mut read_only.clone()), Err(crate::fs::FsError::ReadOnly));
}
