use crate::fs::disk::DiskIo;
use crate::fs::exfat::{
    image_write::{
        create, recover_create, replace, ImageWriteError, RecoveryError, RecoveryOutcome,
    },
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
    Prefix(usize),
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
        Self::open_mode(path, payload, false)
    }

    fn baseline(path: &Path, payload: u64) -> Self {
        Self::open_mode(path, payload, true)
    }

    fn open_mode(path: &Path, payload: u64, ro: bool) -> Self {
        let file = OpenOptions::new().read(true).write(!ro).open(path).unwrap();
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
            ro,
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
                Persist::Prefix(n) => n,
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
        if self
            .fail_read
            .is_some_and(|bad| (lba..lba + dest.len() as u64 / 512).contains(&bad))
        {
            return Err(FsError::IoError);
        }
        self.file
            .read_exact_at(dest, lba * 512)
            .map_err(|_| FsError::IoError)
    }

    fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), FsError> {
        assert!(!self.ro);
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
        assert!(!self.ro);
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

impl Drop for ImageDisk {
    fn drop(&mut self) {
        // A parallel test may be between fork and exec, still holding a
        // duplicate descriptor. Release the advisory lock before reopening.
        self.file.unlock().unwrap();
    }
}

fn replaced(disk: &mut ImageDisk) -> Result<(), ImageWriteError> {
    let capacity = disk.capacity();
    replace(disk, capacity, MountAccess::ReadWrite, "NOTE.TXT", &NEW)
}

fn recover(
    disk: &mut ImageDisk,
    baseline: &Path,
    name: &str,
    data: &[u8],
) -> Result<RecoveryOutcome, RecoveryError> {
    let mut source = ImageDisk::baseline(baseline, disk.payload);
    let cap = disk.capacity();
    assert_eq!(source.capacity(), cap);
    recover_create(disk, &mut source, cap, MountAccess::ReadWrite, name, data)
}

fn content(path: &Path, payload: u64) -> [u8; OLD.len()] {
    content_sized(path, payload, OLD.len()).try_into().unwrap()
}

fn content_sized(path: &Path, payload: u64, len: usize) -> Vec<u8> {
    let mut fs = ExfatFs::new(Box::new(ImageDisk::open(path, payload))).unwrap();
    fs.mount().unwrap();
    read_file(&fs, "/note.txt", len)
}

fn read_file(fs: &ExfatFs, name: &str, len: usize) -> Vec<u8> {
    let mut reader = fs.open(name).unwrap();
    let mut bytes = vec![0; len];
    assert_eq!(reader.read(&mut bytes).unwrap(), bytes.len());
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    bytes
}

// Extend the mkfs fixture across two clusters. For the FAT case place the
// second cluster away from the first, so sequential LBA writes cannot pass.
fn extend_fixture(path: &Path, g: Geometry, gap: u32, old: &[u8]) -> (u32, u32, u64) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let first = ((g.payload - g.heap) / 8) as u32 + 2;
    let second = first + gap;
    let second_lba = g.heap + u64::from(second - 2) * 8;
    set_bitmap(&file, g, second, true);
    if gap > 1 {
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
    set[33] = if gap > 1 { 1 } else { 3 };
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
fn create_fragmented_file_and_inject_every_barrier_failure() {
    const NAME: &str = "New-1.txt";
    const END: usize = 480; // Last entry of a sector; both secondaries in the next one.
    let temp = Temp::new();
    let base = temp.path("create-base.img");
    let geo = fixture(&base);
    let old = vec![0x55; 4096 + 400];
    let (existing, occupied, _) = extend_fixture(&base, geo, 2, &old);
    let first = existing + 1;
    let second = occupied + 1;
    let new_lba = |cluster| geo.heap + u64::from(cluster - 2) * 8;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&base)
        .unwrap();
    let mut root = [0; 512];
    file.read_exact_at(&mut root, geo.root * 512).unwrap();
    let prior_end = root.chunks_exact(32).position(|slot| slot[0] == 0).unwrap() * 32;
    for slot in root[prior_end..END].chunks_exact_mut(32) {
        slot[0] = 0x05; // Inactive primary entries; no reuse by this create.
    }
    file.write_all_at(&root, geo.root * 512).unwrap();
    for cluster in [first, second] {
        file.write_all_at(&[0xcc; 4096], new_lba(cluster) * 512)
            .unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    check(&base);
    let baseline = fs::read(&base).unwrap();

    // Build an independent byte oracle, including slack and adjacent live FAT entries.
    let data: Vec<u8> = (0..4496)
        .map(|i| ((i / 512) * 23 + i % 197) as u8)
        .collect();
    let from_base = |lba: u64| -> [u8; 512] {
        let offset = lba as usize * 512;
        baseline[offset..offset + 512].try_into().unwrap()
    };
    let mut boot = from_base(0);
    boot[106] = 2;
    boot[112] = 0xff;
    let mut writes = vec![(0, boot)];
    let mut body = [0; 8192];
    body[..data.len()].copy_from_slice(&data);
    let lbas = (new_lba(first)..new_lba(first) + 8).chain(new_lba(second)..new_lba(second) + 8);
    writes.extend(lbas.zip(body.chunks_exact(512).map(|s| s.try_into().unwrap())));

    assert!(second < 128);
    let mut fat = from_base(geo.fat);
    fat[first as usize * 4..][..4].copy_from_slice(&second.to_le_bytes());
    fat[second as usize * 4..][..4].fill(0xff);
    writes.push((geo.fat, fat));
    let bitmap_step = 2 + 2 * writes.len();
    let mut bitmap = from_base(geo.bitmap);
    for cluster in [first, second] {
        let bit = (cluster - 2) as usize;
        bitmap[bit / 8] |= 1 << (bit % 8);
    }
    writes.push((geo.bitmap, bitmap));

    let mut set = [0; 96];
    set[0..5].copy_from_slice(&[0x85, 2, 0, 0, 0x20]);
    for offset in [8, 12, 16] {
        set[offset..offset + 4].copy_from_slice(&[0, 0, 0x21, 0x5c]);
    }
    set[22..25].fill(0x80);
    set[32..38].copy_from_slice(&[0xc0, 1, 0, 9, 0xc1, 0x1d]);
    set[40..48].copy_from_slice(&4496u64.to_le_bytes());
    set[52..56].copy_from_slice(&first.to_le_bytes());
    set[56..64].copy_from_slice(&4496u64.to_le_bytes());
    set[64] = 0xc1;
    for (word, c) in set[66..].chunks_exact_mut(2).zip(NAME.bytes()) {
        word[0] = c;
    }
    fix_entry_checksum(&mut set);
    root[END + 1..].copy_from_slice(&set[1..32]);
    let mut root_next = from_base(geo.root + 1);
    root_next[..64].copy_from_slice(&set[32..]);
    writes.extend([(geo.root, root), (geo.root + 1, root_next)]);
    let publish_step = 2 + 2 * writes.len();
    root[END] = 0x85;
    writes.push((geo.root, root));
    let clean_step = 2 + 2 * writes.len();
    boot[106] = 0;
    writes.push((0, boot));

    let order: Vec<_> = std::iter::once(Action::Flush)
        .chain(
            writes
                .iter()
                .flat_map(|&(lba, _)| [Action::Write(lba), Action::Flush]),
        )
        .collect();
    let mut orphans = 0;
    let mut failures = 0;
    let mut recovered = 0;
    for cut in std::iter::once(None).chain((1..=order.len()).flat_map(|step| {
        [
            Persist::None,
            Persist::Prefix(256),
            Persist::Prefix(481),
            Persist::All,
        ]
        .map(move |mode| Some((step, mode)))
    })) {
        let path = temp.path("create-copy.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geo.payload);
        disk.fault = cut;
        let step = cut.map_or(order.len(), |(step, _)| step);
        let err = FsError::IoError;
        let expected = match cut {
            None => Ok(()),
            Some((1, _)) => Err(ImageWriteError::Rejected(err)),
            Some((n, _)) if n < publish_step => Err(ImageWriteError::Publication(
                PublishFailure::Unpublished(err),
            )),
            Some((n, _)) if n < clean_step => {
                Err(ImageWriteError::Publication(PublishFailure::Unknown(err)))
            }
            Some(_) => Err(ImageWriteError::Publication(PublishFailure::Published(err))),
        };
        let cap = disk.capacity();
        assert_eq!(
            create(&mut disk, cap, MountAccess::ReadWrite, NAME, &data),
            expected,
            "{cut:?}"
        );
        assert_eq!(disk.actions, order[..step], "{cut:?}");
        drop(disk);

        let durable = |write_step| match cut {
            None => 512,
            Some((n, _)) if n < write_step => 0,
            Some((n, _)) if n > write_step + 1 => 512,
            Some((_, Persist::None)) => 0,
            Some((_, Persist::Prefix(n))) => n,
            Some((_, Persist::All)) => 512,
        };
        let mut expected_image = baseline.clone();
        for (i, (lba, bytes)) in writes.iter().enumerate() {
            let offset = *lba as usize * 512;
            let n = durable(2 + 2 * i);
            expected_image[offset..offset + n].copy_from_slice(&bytes[..n]);
        }
        let visible = durable(publish_step) > END;
        let orphan = durable(bitmap_step) > 0 && !visible;
        if orphan {
            orphans += 1;
            assert_eq!(expected_image[106], 2);
        }
        failures += usize::from(cut.is_some());

        let mut ro = ExfatFs::new(Box::new(ImageDisk::open(&path, geo.payload))).unwrap();
        ro.mount().unwrap();
        assert_eq!(read_file(&ro, "/note.txt", old.len()), old, "{cut:?}");
        if visible {
            assert_eq!(read_file(&ro, "/new-1.TXT", data.len()), data, "{cut:?}");
        } else {
            assert!(
                matches!(ro.open("/new-1.TXT"), Err(FsError::NotFound)),
                "{cut:?}"
            );
        }
        drop(ro);
        // fsck -n 1.2.9 does not detect bitmap bits set without an owner.
        // The byte oracle and RO checks above are required even if it reports clean.
        check(&path);
        if expected_image[106] == 2 {
            let mut disk = ImageDisk::open(&path, geo.payload);
            assert_eq!(
                create(&mut disk, cap, MountAccess::ReadWrite, "OTHER.BIN", &NEW),
                Err(ImageWriteError::Rejected(FsError::NotSupported)),
                "dirty image admitted after {cut:?}"
            );
            assert!(disk.actions.is_empty());
        }
        assert!(
            fs::read(&path).unwrap() == expected_image,
            "unexpected bytes: {cut:?}"
        );

        let mut repaired = expected_image.clone();
        let dirty = repaired[106] == 2;
        let mut undo = Vec::new();
        if dirty && !visible {
            for lba in [geo.root + 1, geo.root, geo.bitmap, geo.fat] {
                let offset = lba as usize * 512;
                let range = offset..offset + 512;
                if repaired[range.clone()] != baseline[range.clone()] {
                    repaired[range.clone()].copy_from_slice(&baseline[range]);
                    undo.push(lba);
                }
            }
        }
        let mut recovery_order = Vec::new();
        if dirty {
            repaired[106] = 0;
            recovery_order.push(Action::Flush);
            for lba in undo.into_iter().chain([0]) {
                recovery_order.extend([Action::Write(lba), Action::Flush]);
            }
        }

        // The fullest unpublished state exercises every undo and clean
        // write and barrier. Each failure has its own exact byte oracle.
        if cut.is_some_and(|(step, mode)| step == publish_step && matches!(mode, Persist::None)) {
            exercise_recovery_faults(
                &temp,
                &base,
                geo,
                NAME,
                &data,
                &old,
                &expected_image,
                &repaired,
                &recovery_order,
            );
        }
        let mut disk = ImageDisk::open(&path, geo.payload);
        assert_eq!(
            recover(&mut disk, &base, NAME, &data),
            Ok(if !dirty {
                RecoveryOutcome::AlreadyClean
            } else if visible {
                RecoveryOutcome::KeptPublished
            } else {
                RecoveryOutcome::RolledBack
            }),
            "recover {cut:?}"
        );
        assert_eq!(disk.actions, recovery_order, "recover {cut:?}");
        drop(disk);
        assert!(fs::read(&path).unwrap() == repaired, "recover {cut:?}");
        if dirty {
            recovered += 1;
            check(&path);
            check_reopened(&path, geo, NAME, &data, &old, visible);
        }
    }
    assert!(orphans > 0);
    println!("create: fsck.exfat -n passed on success and {failures} fault images ({orphans} orphaned allocations detected by the byte oracle)");
    println!("recover: {recovered} dirty images recovered, checked and reopened");
}

fn check_reopened(path: &Path, geo: Geometry, name: &str, data: &[u8], old: &[u8], visible: bool) {
    let mut ro = ExfatFs::new(Box::new(ImageDisk::open(path, geo.payload))).unwrap();
    ro.mount().unwrap();
    assert_eq!(read_file(&ro, "/note.txt", old.len()), old);
    let path_name = format!("/{name}");
    if visible {
        assert_eq!(read_file(&ro, &path_name, data.len()), data);
    } else {
        assert!(matches!(ro.open(&path_name), Err(FsError::NotFound)));
    }
}

fn exercise_recovery_faults(
    temp: &Temp,
    base: &Path,
    geo: Geometry,
    name: &str,
    data: &[u8],
    old: &[u8],
    damaged: &[u8],
    repaired: &[u8],
    order: &[Action],
) {
    assert_eq!(
        order,
        &[
            Action::Flush,
            Action::Write(geo.root + 1),
            Action::Flush,
            Action::Write(geo.root),
            Action::Flush,
            Action::Write(geo.bitmap),
            Action::Flush,
            Action::Write(geo.fat),
            Action::Flush,
            Action::Write(0),
            Action::Flush,
        ]
    );
    let path = temp.path("recovery-copy.img");
    for step in 1..=order.len() {
        for mode in [
            Persist::None,
            Persist::Prefix(1),
            Persist::Prefix(256),
            Persist::Prefix(500),
            Persist::All,
        ] {
            fs::write(&path, damaged).unwrap();
            let mut disk = ImageDisk::open(&path, geo.payload);
            disk.fault = Some((step, mode));
            assert_eq!(
                recover(&mut disk, base, name, data),
                Err(if step == 1 {
                    RecoveryError::Rejected(FsError::IoError)
                } else {
                    RecoveryError::Interrupted(FsError::IoError)
                }),
                "{step} {mode:?}"
            );
            assert_eq!(disk.actions, order[..step]);
            drop(disk);

            let mut expected = damaged.to_vec();
            for (i, action) in order[..step].iter().enumerate() {
                if let Action::Write(lba) = action {
                    let offset = *lba as usize * 512;
                    let n = if i + 2 < step {
                        512
                    } else {
                        match mode {
                            Persist::None => 0,
                            Persist::Prefix(n) => n,
                            Persist::All => 512,
                        }
                    };
                    let range = offset..offset + n;
                    expected[range.clone()].copy_from_slice(&repaired[range]);
                }
            }
            assert!(fs::read(&path).unwrap() == expected, "{step} {mode:?}");
            check_reopened(&path, geo, name, data, old, false);

            let mut disk = ImageDisk::open(&path, geo.payload);
            assert_eq!(
                recover(&mut disk, base, name, data),
                Ok(if expected[106] == 2 {
                    RecoveryOutcome::RolledBack
                } else {
                    RecoveryOutcome::AlreadyClean
                }),
                "retry {step} {mode:?}"
            );
            drop(disk);
            assert!(
                fs::read(&path).unwrap() == repaired,
                "retry {step} {mode:?}"
            );
            check(&path);
            check_reopened(&path, geo, name, data, old, false);
        }
    }
    println!(
        "recover: {} interrupted rollbacks, all revalidated after reopening",
        order.len() * 5
    );

    // Strict admission excludes any remaining orphan; this also proves the
    // reclaimed clusters can be allocated again and their slack overwritten.
    let mut disk = ImageDisk::open(&path, geo.payload);
    let cap = disk.capacity();
    create(&mut disk, cap, MountAccess::ReadWrite, name, data).unwrap();
    drop(disk);
    check(&path);
    check_reopened(&path, geo, name, data, old, true);
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn recovery_rejects_unproven_ownership_without_writes() {
    const NAME: &str = "NEW.TXT";
    let temp = Temp::new();
    let base = temp.path("baseline.img");
    let source = temp.path("interrupted.img");
    let candidate = temp.path("candidate.img");
    let geo = fixture(&base);
    fs::copy(&base, &source).unwrap();
    let mut disk = ImageDisk::open(&source, geo.payload);
    // Obtain a fully staged create with only its primary EntryType hidden.
    // 1 probe, then boot, 8 payload, FAT, bitmap, and one directory sector.
    disk.fault = Some((26, Persist::None));
    let cap = disk.capacity();
    assert_eq!(
        create(&mut disk, cap, MountAccess::ReadWrite, NAME, &NEW),
        Err(ImageWriteError::Publication(PublishFailure::Unknown(
            FsError::IoError
        )))
    );
    drop(disk);
    let baseline = fs::read(&base).unwrap();
    let interrupted = fs::read(&source).unwrap();
    let root = geo.root as usize * 512;
    let end = baseline[root..root + 512]
        .chunks_exact(32)
        .position(|s| s[0] == 0)
        .unwrap()
        * 32;
    let live = ((geo.payload - geo.heap) / 8) as usize;
    let file_offset = geo.payload as usize * 512;
    let new_offset = file_offset + 4096;
    let bitmap = geo.bitmap as usize * 512;
    let fat = geo.fat as usize * 512;

    for case in [
        "live-data",
        "live-slack",
        "live-bit-clear",
        "foreign-orphan",
        "foreign-fat",
        "wrong-dir-shape",
        "published-with-free-chain",
        "allocation-out-of-order",
        "dirty-with-media-error",
        "differing-backup",
        "clean-with-orphans",
        "wrong-name",
        "wrong-payload",
        "unreadable",
        "ro",
        "cancel",
        "no-barrier",
    ] {
        let mut before = interrupted.clone();
        let mut name = NAME;
        let mut data = &NEW;
        let mut err = FsError::NotSupported;
        match case {
            "live-data" => before[file_offset] ^= 1,
            "live-slack" => before[file_offset + OLD.len()] ^= 1,
            "live-bit-clear" => before[bitmap + live / 8] &= !(1 << (live % 8)),
            "foreign-orphan" => before[bitmap + (live + 2) / 8] |= 1 << ((live + 2) % 8),
            "foreign-fat" => before[fat + (live + 4) * 4] = 2,
            "wrong-dir-shape" => before[root + end + 1] = 3,
            "published-with-free-chain" => {
                before[root + end] = 0x85;
                before[bitmap..bitmap + 512].copy_from_slice(&baseline[bitmap..bitmap + 512]);
            }
            "allocation-out-of-order" => {
                before[new_offset] = baseline[new_offset];
            }
            "dirty-with-media-error" => before[106] |= 4,
            "differing-backup" => before[12 * 512 + 112] = 0xff,
            "clean-with-orphans" => before[106] = 0,
            "wrong-name" => name = "BAD.TXT",
            "wrong-payload" => data = &OLD,
            "unreadable" => err = FsError::IoError,
            "ro" => err = FsError::ReadOnly,
            "cancel" => err = FsError::Cancelled,
            "no-barrier" => {}
            _ => unreachable!(),
        }
        fs::write(&candidate, &before).unwrap();
        let mut disk = ImageDisk::open(&candidate, geo.payload);
        match case {
            "no-barrier" => disk.skip_flush = true,
            "unreadable" => disk.fail_read = Some(geo.payload),
            "ro" => disk.ro = true,
            "cancel" => crate::CANCEL_AFTER.set(Some(30)),
            _ => {}
        }
        assert_eq!(
            recover(&mut disk, &base, name, data),
            Err(RecoveryError::Rejected(err)),
            "{case}"
        );
        assert_eq!(
            disk.actions.as_slice(),
            if disk.skip_flush {
                &[Action::Flush][..]
            } else {
                &[]
            },
            "{case}"
        );
        drop(disk);
        assert!(fs::read(&candidate).unwrap() == before, "{case}");
    }
    assert!(fs::read(&base).unwrap() == baseline);
}

#[test]
#[ignore = "requires mkfs.exfat and fsck.exfat; run make exfat-image-write-test"]
fn create_checks_admission_and_can_be_reopened_for_replacement() {
    let temp = Temp::new();
    let base = temp.path("create-checks.img");
    let geo = fixture(&base);
    for case in [
        "exists",
        "empty",
        "oversize",
        "bad-name",
        "no-room",
        "unsafe-tail",
        "dirty",
        "cancel",
        "no-barrier",
        "ro",
        "4Kn",
    ] {
        let path = temp.path("admission.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geo.payload);
        let (mut name, mut data) = ("NEW.TXT", NEW.to_vec());
        let err = match case {
            "exists" => {
                name = "NOTE.txt";
                FsError::AlreadyExists
            }
            "empty" => {
                data.clear();
                FsError::NotSupported
            }
            "oversize" => {
                data.resize(128 * 1024 + 1, 0);
                FsError::NotSupported
            }
            "bad-name" => {
                name = "../x";
                FsError::NotSupported
            }
            "no-room" | "unsafe-tail" => {
                let mut root = [0; 4096];
                disk.file.read_exact_at(&mut root, geo.root * 512).unwrap();
                let end = root.chunks_exact(32).position(|slot| slot[0] == 0).unwrap() * 32;
                if case == "no-room" {
                    for slot in root[end..4000].chunks_exact_mut(32) {
                        slot[0] = 0x05;
                    }
                } else {
                    root[end + 96] = 0x85;
                }
                disk.file.write_all_at(&root, geo.root * 512).unwrap();
                if case == "no-room" {
                    FsError::DiskFull
                } else {
                    FsError::NotSupported
                }
            }
            "dirty" => {
                disk.file.write_all_at(&[2], 106).unwrap();
                FsError::NotSupported
            }
            "cancel" => {
                crate::CANCEL_AFTER.set(Some(2));
                FsError::Cancelled
            }
            "no-barrier" => {
                disk.skip_flush = true;
                FsError::NotSupported
            }
            "ro" => {
                disk.ro = true;
                FsError::ReadOnly
            }
            "4Kn" => {
                disk.sector_size = 4096;
                FsError::NotSupported
            }
            _ => unreachable!(),
        };
        let before = fs::read(&path).unwrap();
        let cap = disk.capacity();
        assert_eq!(
            create(&mut disk, cap, MountAccess::ReadWrite, name, &data),
            Err(ImageWriteError::Rejected(err)),
            "{case}"
        );
        assert_eq!(
            disk.actions.as_slice(),
            if disk.skip_flush {
                &[Action::Flush][..]
            } else {
                &[]
            },
            "{case}"
        );
        assert!(fs::read(&path).unwrap() == before, "{case}");
    }

    // Clean, maximum-size create is admitted by the existing replacement path.
    let mut disk = ImageDisk::open(&base, geo.payload);
    let cap = disk.capacity();
    let data = vec![0x8e; 128 * 1024];
    create(&mut disk, cap, MountAccess::ReadWrite, "MAX.BIN", &data).unwrap();
    drop(disk);
    check(&base);
    let mut ro = ExfatFs::new(Box::new(ImageDisk::open(&base, geo.payload))).unwrap();
    ro.mount().unwrap();
    assert_eq!(read_file(&ro, "/max.bin", data.len()), data);
    drop(ro);
    let mut disk = ImageDisk::open(&base, geo.payload);
    let replacement = vec![0xd5; data.len()];
    replace(
        &mut disk,
        cap,
        MountAccess::ReadWrite,
        "max.bin",
        &replacement,
    )
    .unwrap();
    drop(disk);
    check(&base);
    let mut ro = ExfatFs::new(Box::new(ImageDisk::open(&base, geo.payload))).unwrap();
    ro.mount().unwrap();
    assert_eq!(read_file(&ro, "/MAX.BIN", replacement.len()), replacement);
    assert_eq!(read_file(&ro, "/note.txt", OLD.len()), OLD);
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
        let (_, _, tail) = extend_fixture(&base, geo, if fragmented { 5 } else { 1 }, &old);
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
            [Persist::None, Persist::Prefix(256), Persist::All].map(move |mode| Some((step, mode)))
        })) {
            let path = temp.path("multi-copy.img");
            fs::copy(&base, &path).unwrap();
            let mut disk = ImageDisk::open(&path, geo.payload);
            disk.fault = cut;
            let err = FsError::IoError;
            let step = cut.map_or(order.len(), |(step, _)| step);
            let expected = match cut {
                None => Ok(()),
                Some((1, _)) => Err(ImageWriteError::Rejected(err)),
                Some((2 | 3, _)) => Err(ImageWriteError::Publication(PublishFailure::Unpublished(
                    err,
                ))),
                Some((n, _)) if n < clearing => {
                    Err(ImageWriteError::Publication(PublishFailure::Unknown(err)))
                }
                Some(_) => Err(ImageWriteError::Publication(PublishFailure::Published(err))),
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
                    Some((_, Persist::Prefix(n))) => n,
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
    let (first, second, tail) = extend_fixture(&base, geo, 5, &old);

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
            Err(ImageWriteError::Rejected(expected)),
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
        [Persist::None, Persist::Prefix(256), Persist::All].map(move |mode| Some((step, mode)))
    })) {
        let path = temp.path("copy.img");
        fs::copy(&base, &path).unwrap();
        let mut disk = ImageDisk::open(&path, geometry.payload);
        disk.fault = cut;
        let err = FsError::IoError;
        let step = cut.map_or(OK_ORDER.len(), |(step, _)| step);
        let expected = match cut {
            None => Ok(()),
            Some((1, _)) => Err(ImageWriteError::Rejected(err)),
            Some((2 | 3, _)) => Err(ImageWriteError::Publication(PublishFailure::Unpublished(
                err,
            ))),
            Some((4 | 5, _)) => Err(ImageWriteError::Publication(PublishFailure::Unknown(err))),
            Some(_) => Err(ImageWriteError::Publication(PublishFailure::Published(err))),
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
                    Persist::Prefix(n) => n.min(OLD.len()),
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
            Err(ImageWriteError::Rejected(expected)),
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
