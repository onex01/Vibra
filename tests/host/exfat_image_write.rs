use crate::fs::disk::DiskIo;
use crate::fs::exfat::{
    image_write::{replace, ReplaceError},
    ExfatFs,
};
use crate::fs::vfs::{FileSystem, FsError};
use crate::fs::write_contract::{MountAccess, PublishFailure};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const OLD: [u8; 400] = [0x55; 400];
const NEW: [u8; 400] = [0xaa; 400];
const OK_ORDER: &[Action] = &[
    Action::Flush,
    Action::Write(0),
    Action::Flush,
    Action::Payload,
    Action::Flush,
    Action::Write(0),
    Action::Flush,
];

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let out = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(out.status.success());
        Self(PathBuf::from(
            std::str::from_utf8(&out.stdout).unwrap().trim_end(),
        ))
    }
    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(tool: &str, flags: &[&str], path: &Path) {
    let out = Command::new(tool)
        .args(flags)
        .arg(path)
        .output()
        .expect(tool);
    assert!(
        out.status.success(),
        "{tool} {flags:?}: {}\n{}{}",
        path.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn check(path: &Path) {
    run("fsck.exfat", &["-n"], path);
}

#[derive(Clone, Copy)]
struct Geometry {
    root: u64,
    bitmap: u64,
    upcase: u64,
    payload: u64,
    heap: u64,
    fat: u64,
}

fn fixture(path: &Path) -> Geometry {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    file.set_len(16 * 1024 * 1024).unwrap();
    run(
        "mkfs.exfat",
        &["-s", "512", "-c", "4096", "-L", "RWTEST"],
        path,
    );
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let heap = u32::from_le_bytes(boot[88..92].try_into().unwrap()) as u64;
    let root = u32::from_le_bytes(boot[96..100].try_into().unwrap());
    let lba = |cluster: u32| heap + u64::from(cluster - 2) * 8;
    let mut dir = [0; 512];
    file.read_exact_at(&mut dir, lba(root) * 512).unwrap();
    let mut slots = dir.chunks_exact(32);
    let bitmap = slots.find(|slot| slot[0] == 0x81).unwrap();
    let bitmap = lba(u32::from_le_bytes(bitmap[20..24].try_into().unwrap()));
    let upcase = slots.find(|slot| slot[0] == 0x82).unwrap();
    let upcase = lba(u32::from_le_bytes(upcase[20..24].try_into().unwrap()));
    let end = dir.chunks_exact(32).position(|slot| slot[0] == 0).unwrap() * 32;

    let payload = root + 1;
    let index = payload - 2;
    let byte_offset = bitmap * 512 + u64::from(index / 8);
    let mut byte = [0; 1];
    file.read_exact_at(&mut byte, byte_offset).unwrap();
    assert_eq!(byte[0] & (1 << (index % 8)), 0);
    byte[0] |= 1 << (index % 8);
    file.write_all_at(&byte, byte_offset).unwrap();

    let mut set = [0; 96];
    set[0] = 0x85;
    set[1] = 2;
    set[4] = 0x20;
    for offset in [8, 12, 16] {
        // 2026-01-01 00:00:00, UTC.
        set[offset..offset + 4].copy_from_slice(&0x5c21_0000u32.to_le_bytes());
    }
    set[22..25].fill(0x80);
    set[32] = 0xc0;
    set[33] = 3;
    set[35] = 8;
    // exFAT name hash for UTF-16LE "NOTE.TXT".
    set[36..38].copy_from_slice(&0x2c4cu16.to_le_bytes());
    set[40..48].copy_from_slice(&(OLD.len() as u64).to_le_bytes());
    set[52..56].copy_from_slice(&payload.to_le_bytes());
    set[56..64].copy_from_slice(&(OLD.len() as u64).to_le_bytes());
    set[64] = 0xc1;
    for (i, c) in b"note.txt".iter().enumerate() {
        set[66 + i * 2] = *c;
    }
    fix_entry_checksum(&mut set);
    file.write_all_at(&set, lba(root) * 512 + end as u64)
        .unwrap();
    // Include nonzero slack to prove the update preserves bytes outside EOF.
    file.write_all_at(&[0x79; 512], lba(payload) * 512).unwrap();
    file.write_all_at(&OLD, lba(payload) * 512).unwrap();
    file.sync_all().unwrap();
    check(path);
    Geometry {
        root: lba(root),
        bitmap,
        upcase,
        payload: lba(payload),
        heap,
        fat: u32::from_le_bytes(boot[80..84].try_into().unwrap()) as u64,
    }
}

fn fix_entry_checksum(set: &mut [u8]) {
    set[2..4].fill(0);
    let mut sum = 0u16;
    for i in 0..set.len() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = (sum >> 1 | sum << 15).wrapping_add(u16::from(set[i]));
    }
    set[2..4].copy_from_slice(&sum.to_le_bytes());
}

#[derive(Debug, PartialEq)]
enum Action {
    Flush,
    Write(u64),
    Payload,
}

#[derive(Clone, Copy, Debug)]
enum Persist {
    None,
    Prefix,
    All,
}

struct ImageDisk {
    file: File,
    actions: Vec<Action>,
    pending: Option<(u64, Vec<u8>)>,
    fault: Option<(usize, Persist)>,
    payload: u64,
    skip_flush: bool,
    ro: bool,
    sector_size: usize,
    fail_read: Option<u64>,
}

impl ImageDisk {
    fn open(path: &Path, payload: u64) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        assert!(file.metadata().unwrap().is_file());
        // Private disposable images plus a lock held for the adapter's lifetime.
        // The lock only excludes cooperating openers, not a mounted filesystem.
        file.try_lock().unwrap();
        Self {
            file,
            actions: Vec::new(),
            pending: None,
            fault: None,
            payload,
            skip_flush: false,
            ro: false,
            sector_size: 512,
            fail_read: None,
        }
    }

    fn capacity(&self) -> u64 {
        self.file.metadata().unwrap().len() / 512
    }

    fn persist(&mut self, mode: Persist) -> Result<(), FsError> {
        if let Some((lba, bytes)) = self.pending.take() {
            let n = match mode {
                Persist::None => 0,
                Persist::Prefix => 256,
                Persist::All => bytes.len(),
            };
            self.file
                .write_all_at(&bytes[..n], lba * 512)
                .map_err(|_| FsError::IoError)?;
        }
        self.file.sync_all().map_err(|_| FsError::IoError)
    }

    fn fail(&mut self) -> Result<(), FsError> {
        if let Some((step, mode)) = self.fault {
            assert!(
                self.actions.len() <= step,
                "I/O attempted after fault: {:?}",
                self.actions
            );
            if self.actions.len() == step {
                self.persist(mode)?;
                return Err(FsError::IoError);
            }
        }
        Ok(())
    }
}

impl DiskIo for ImageDisk {
    fn read(&mut self, lba: u64, dest: &mut [u8]) -> Result<(), FsError> {
        assert!(self.pending.is_none());
        assert!(
            self.actions.is_empty(),
            "all preflight reads must precede the first barrier"
        );
        if self.fail_read == Some(lba) {
            return Err(FsError::IoError);
        }
        self.file
            .read_exact_at(dest, lba * 512)
            .map_err(|_| FsError::IoError)
    }

    fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), FsError> {
        assert!(self.pending.is_none());
        assert_eq!(data.len(), 512);
        self.actions.push(if lba == self.payload {
            Action::Payload
        } else {
            Action::Write(lba)
        });
        self.pending = Some((lba, data.to_vec()));
        self.fail()
    }

    fn flush(&mut self) -> Result<(), FsError> {
        self.actions.push(Action::Flush);
        if self.skip_flush {
            return Err(FsError::NotSupported);
        }
        self.fail()?;
        self.persist(Persist::All)
    }
    fn is_read_only(&self) -> bool {
        self.ro
    }
    fn sector_size(&self) -> usize {
        self.sector_size
    }
}

fn replaced(disk: &mut ImageDisk) -> Result<(), ReplaceError> {
    let capacity = disk.capacity();
    replace(disk, capacity, MountAccess::ReadWrite, "NOTE.TXT", &NEW)
}

fn content(path: &Path, payload: u64) -> [u8; OLD.len()] {
    content_sized(path, payload, OLD.len()).try_into().unwrap()
}

fn content_sized(path: &Path, payload: u64, len: usize) -> Vec<u8> {
    let mut fs = ExfatFs::new(Box::new(ImageDisk::open(path, payload))).unwrap();
    fs.mount().unwrap();
    let mut reader = fs.open("/note.txt").unwrap();
    let mut bytes = vec![0; len];
    assert_eq!(reader.read(&mut bytes).unwrap(), bytes.len());
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    bytes
}

// Extend the mkfs fixture across two clusters. For the FAT case place the
// second cluster away from the first, so sequential LBA writes cannot pass.
fn extend_fixture(path: &Path, g: Geometry, fragmented: bool, old: &[u8]) -> (u32, u32, u64) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let first = ((g.payload - g.heap) / 8) as u32 + 2;
    let second = first + if fragmented { 5 } else { 1 };
    let second_lba = g.heap + u64::from(second - 2) * 8;
    set_bitmap(&file, g, second, true);
    if fragmented {
        set_fat(&file, g, first, second);
        set_fat(&file, g, second, u32::MAX);
    }
    let mut dir = [0; 512];
    file.read_exact_at(&mut dir, g.root * 512).unwrap();
    let start = dir
        .chunks_exact(32)
        .position(|slot| slot[0] == 0x85)
        .unwrap()
        * 32;
    let set = &mut dir[start..start + 96];
    set[33] = if fragmented { 1 } else { 3 };
    set[40..48].copy_from_slice(&(old.len() as u64).to_le_bytes());
    set[56..64].copy_from_slice(&(old.len() as u64).to_le_bytes());
    fix_entry_checksum(set);
    file.write_all_at(&dir, g.root * 512).unwrap();

    file.write_all_at(&old[..4096], g.payload * 512).unwrap();
    file.write_all_at(&[0x79; 4096], second_lba * 512).unwrap();
    file.write_all_at(&old[4096..], second_lba * 512).unwrap();
    file.sync_all().unwrap();
    drop(file);
    check(path);
    (first, second, second_lba)
}

fn set_fat(file: &File, g: Geometry, cluster: u32, value: u32) {
    file.write_all_at(&value.to_le_bytes(), g.fat * 512 + u64::from(cluster) * 4)
        .unwrap();
}

fn set_bitmap(file: &File, g: Geometry, cluster: u32, allocated: bool) {
    let index = cluster - 2;
    let offset = g.bitmap * 512 + u64::from(index / 8);
    let bit = 1 << (index % 8);
    let mut byte = [0];
    file.read_exact_at(&mut byte, offset).unwrap();
    assert_ne!(byte[0] & bit != 0, allocated);
    byte[0] ^= bit;
    file.write_all_at(&byte, offset).unwrap();
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn multi_sector_replacement_and_faults_at_each_barrier() {
    let temp = Temp::new();
    // A partial last sector longer than the 256-byte torn-write prefix.
    let old = vec![0x55; 4096 + 400];
    let new = vec![0xaa; old.len()];
    for fragmented in [false, true] {
        let base = temp.path(if fragmented {
            "fat.img"
        } else {
            "contiguous.img"
        });
        let geo = fixture(&base);
        let (_, _, tail) = extend_fixture(&base, geo, fragmented, &old);
        assert_eq!(content_sized(&base, geo.payload, old.len()), old);
        let baseline = fs::read(&base).unwrap();
        let lbas: Vec<_> = (geo.payload..geo.payload + 8).chain([tail]).collect();
        let mut order = vec![Action::Flush, Action::Write(0), Action::Flush];
        for &lba in &lbas {
            order.push(if lba == geo.payload {
                Action::Payload
            } else {
                Action::Write(lba)
            });
            order.push(Action::Flush);
        }
        order.extend([Action::Write(0), Action::Flush]);
        let clearing = order.len() - 1;

        for cut in std::iter::once(None).chain((1..=order.len()).flat_map(|step| {
            [Persist::None, Persist::Prefix, Persist::All].map(move |mode| Some((step, mode)))
        })) {
            let path = temp.path("multi-copy.img");
            fs::copy(&base, &path).unwrap();
            let mut disk = ImageDisk::open(&path, geo.payload);
            disk.fault = cut;
            let err = FsError::IoError;
            let step = cut.map_or(order.len(), |(step, _)| step);
            let expected = match cut {
                None => Ok(()),
                Some((1, _)) => Err(ReplaceError::Rejected(err)),
                Some((2 | 3, _)) => {
                    Err(ReplaceError::Publication(PublishFailure::Unpublished(err)))
                }
                Some((n, _)) if n < clearing => {
                    Err(ReplaceError::Publication(PublishFailure::Unknown(err)))
                }
                Some(_) => Err(ReplaceError::Publication(PublishFailure::Published(err))),
            };
            assert_eq!(
                replace(
                    &mut disk,
                    baseline.len() as u64 / 512,
                    MountAccess::ReadWrite,
                    "note.txt",
                    &new
                ),
                expected,
                "{fragmented}: {cut:?}"
            );
            assert_eq!(disk.actions, order[..step], "{fragmented}: {cut:?}");
            drop(disk);

            let dirty = match cut {
                None | Some((1, _)) => false,
                Some((2 | 3, mode)) => !matches!(mode, Persist::None),
                Some((n, _)) if n < clearing => true,
                Some((_, mode)) => matches!(mode, Persist::None),
            };
            let mut expected_image = baseline.clone();
            let mut expected_file = old.clone();
            expected_image[106] = if dirty { 2 } else { 0 };
            for (i, &lba) in lbas.iter().enumerate() {
                let write_step = 4 + 2 * i;
                let persisted = match cut {
                    None => 512,
                    Some((n, _)) if n < write_step => 0,
                    Some((n, _)) if n > write_step + 1 => 512,
                    Some((_, Persist::None)) => 0,
                    Some((_, Persist::Prefix)) => 256,
                    Some((_, Persist::All)) => 512,
                };
                let start = i * 512;
                let end = (start + persisted).min(old.len());
                expected_file[start..end].copy_from_slice(&new[start..end]);
                let offset = lba as usize * 512;
                expected_image[offset..offset + end - start].copy_from_slice(&new[start..end]);
            }
            assert_eq!(
                content_sized(&path, geo.payload, old.len()),
                expected_file,
                "{fragmented}: {cut:?}"
            );
            check(&path);
            assert!(
                fs::read(&path).unwrap() == expected_image,
                "{fragmented}: {cut:?}"
            );
        }
    }
    println!("fsck.exfat -n passed on contiguous and fragmented outputs: 2 successes, 138 injected failures");
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn refuses_invalid_chain_or_unreadable_tail_without_writes() {
    let temp = Temp::new();
    let base = temp.path("fat.img");
    let geo = fixture(&base);
    let old = vec![0x55; 4096 + 400];
    let (first, second, tail) = extend_fixture(&base, geo, true, &old);

    for case in [
        "cycle",
        "short",
        "long",
        "bad",
        "free",
        "cross-link",
        "tail-read",
    ] {
        let path = temp.path("invalid.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geo.payload);
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(contender.try_lock().is_err());
        let expected = match case {
            "cycle" => {
                set_fat(&disk.file, geo, first, first);
                FsError::NotSupported
            }
            "short" => {
                set_fat(&disk.file, geo, first, u32::MAX);
                FsError::NotSupported
            }
            "long" => {
                set_fat(&disk.file, geo, second, second + 1);
                FsError::NotSupported
            }
            "bad" => {
                set_fat(&disk.file, geo, first, 0xffff_fff7);
                FsError::NotSupported
            }
            "free" => {
                set_bitmap(&disk.file, geo, second, false);
                FsError::NotSupported
            }
            "cross-link" => {
                let root = ((geo.root - geo.heap) / 8) as u32 + 2;
                set_fat(&disk.file, geo, first, root);
                FsError::NotSupported
            }
            "tail-read" => {
                disk.fail_read = Some(tail);
                FsError::IoError
            }
            _ => unreachable!(),
        };
        let before = fs::read(&path).unwrap();
        let capacity = disk.capacity();
        assert_eq!(
            replace(
                &mut disk,
                capacity,
                MountAccess::ReadWrite,
                "note.txt",
                &old
            ),
            Err(ReplaceError::Rejected(expected)),
            "{case}"
        );
        assert!(disk.actions.is_empty(), "{case}");
        assert!(fs::read(&path).unwrap() == before, "{case}");
        drop(disk);
        contender.try_lock().unwrap();
    }
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn success_and_faults_keep_metadata_consistent() {
    let temp = Temp::new();
    let base = temp.path("base.img");
    let geometry = fixture(&base);
    assert_eq!(content(&base, geometry.payload), OLD);
    let baseline = fs::read(&base).unwrap();

    for cut in std::iter::once(None).chain((1..=7).flat_map(|step| {
        [Persist::None, Persist::Prefix, Persist::All].map(move |mode| Some((step, mode)))
    })) {
        let path = temp.path("copy.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geometry.payload);
        disk.fault = cut;
        let err = FsError::IoError;
        let step = cut.map_or(OK_ORDER.len(), |(step, _)| step);
        let expected = match cut {
            None => Ok(()),
            Some((1, _)) => Err(ReplaceError::Rejected(err)),
            Some((2 | 3, _)) => Err(ReplaceError::Publication(PublishFailure::Unpublished(err))),
            Some((4 | 5, _)) => Err(ReplaceError::Publication(PublishFailure::Unknown(err))),
            Some(_) => Err(ReplaceError::Publication(PublishFailure::Published(err))),
        };
        assert_eq!(replaced(&mut disk), expected, "cut: {cut:?}");
        assert_eq!(disk.actions, OK_ORDER[..step], "cut: {cut:?}");
        drop(disk);

        let (published, dirty) = match cut {
            None => (OLD.len(), false),
            Some((1, _)) => (0, false),
            Some((2 | 3, mode)) => (0, !matches!(mode, Persist::None)),
            Some((4 | 5, mode)) => (
                match mode {
                    Persist::None => 0,
                    Persist::Prefix => 256,
                    Persist::All => OLD.len(),
                },
                true,
            ),
            Some((6 | 7, mode)) => (OLD.len(), matches!(mode, Persist::None)),
            Some(_) => unreachable!(),
        };
        let mut expected_bytes = OLD;
        expected_bytes[..published].copy_from_slice(&NEW[..published]);
        assert_eq!(
            content(&path, geometry.payload),
            expected_bytes,
            "cut: {cut:?}"
        );
        let mut actual = fs::read(&path).unwrap();
        assert_eq!(actual[106], if dirty { 2 } else { 0 }, "cut: {cut:?}");
        assert_eq!(actual[107], 0);
        actual[106] = baseline[106];
        let start = geometry.payload as usize * 512;
        actual[start..start + published].copy_from_slice(&OLD[..published]);
        assert!(
            actual == baseline,
            "unexpected changed bytes after cut {cut:?}"
        );
        check(&path);
    }
    println!("fsck.exfat -n passed on base, success and 21 injected failure images");
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn refuses_unsupported_images_or_operations_before_mutation() {
    let temp = Temp::new();
    let base = temp.path("base.img");
    let geo = fixture(&base);
    for case in [
        "ro-device",
        "ro-access",
        "4Kn-device",
        "size-change",
        "absent",
        "capacity",
        "missing-barrier",
        "dirty",
        "media-failure",
        "4Kn-volume",
        "two-fats",
        "boot-checksum",
        "bad-backup",
        "cross-link",
        "unclaimed",
        "upcase",
        "name-hash",
        "fat-chain",
        "subdir",
        "cancel",
    ] {
        let path = temp.path("copy.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geo.payload);
        let mut cap = disk.capacity();
        let mut data = NEW.as_slice();
        let mut name = "NOTE.TXT";
        let mut access = MountAccess::ReadWrite;
        let expected = match case {
            "ro-device" => {
                disk.ro = true;
                FsError::ReadOnly
            }
            "ro-access" => {
                access = MountAccess::ReadOnly;
                FsError::ReadOnly
            }
            "4Kn-device" => {
                disk.sector_size = 4096;
                FsError::NotSupported
            }
            "size-change" => {
                data = &NEW[..399];
                FsError::NotSupported
            }
            "capacity" => {
                cap -= 1;
                FsError::NotSupported
            }
            "absent" => {
                name = "absent.txt";
                FsError::NotFound
            }
            "missing-barrier" => {
                disk.skip_flush = true;
                FsError::NotSupported
            }
            "cancel" => {
                crate::CANCEL_AFTER.set(Some(2));
                FsError::Cancelled
            }
            other => {
                let (offset, value) = match other {
                    "dirty" => (106, 2),
                    "media-failure" => (106, 4),
                    "4Kn-volume" => (108, 12),
                    "two-fats" => (110, 2),
                    "boot-checksum" => (11 * 512, 0),
                    "bad-backup" => (12 * 512 + 106, 2),
                    "unclaimed" => (geo.bitmap * 512, 0xff),
                    "upcase" => (geo.upcase * 512, 0xff),
                    "cross-link" | "name-hash" | "fat-chain" | "subdir" => {
                        let mut dir = [0; 512];
                        disk.file.read_exact_at(&mut dir, geo.root * 512).unwrap();
                        let start = dir
                            .chunks_exact(32)
                            .position(|slot| slot[0] == 0x85)
                            .unwrap()
                            * 32;
                        let set = &mut dir[start..start + 96];
                        match other {
                            "cross-link" => {
                                let mut boot = [0; 512];
                                disk.file.read_exact_at(&mut boot, 0).unwrap();
                                set[52..56].copy_from_slice(&boot[96..100]);
                            }
                            "name-hash" => set[36] ^= 1,
                            "fat-chain" => set[33] = 1,
                            "subdir" => set[4] = 0x10,
                            _ => unreachable!(),
                        }
                        fix_entry_checksum(set);
                        disk.file
                            .write_all_at(set, geo.root * 512 + start as u64)
                            .unwrap();
                        (0, 0xeb) // Preserve the boot jump byte.
                    }
                    _ => unreachable!(),
                };
                if offset != 0 {
                    // Single byte mutation, guaranteed to change the fixture.
                    let mut old = [0; 1];
                    disk.file.read_exact_at(&mut old, offset).unwrap();
                    assert_ne!(old[0], value, "{case}");
                    disk.file.write_all_at(&[value], offset).unwrap();
                }
                FsError::NotSupported
            }
        };
        let before = fs::read(&path).unwrap();
        assert_eq!(
            replace(&mut disk, cap, access, name, data),
            Err(ReplaceError::Rejected(expected)),
            "{case}"
        );
        let expected_actions: &[Action] = if disk.skip_flush {
            &[Action::Flush]
        } else {
            &[]
        };
        assert_eq!(disk.actions, expected_actions, "{case}");
        assert!(
            fs::read(&path).unwrap() == before,
            "image changed for {case}"
        );
    }
}
