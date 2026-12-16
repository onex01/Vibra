use crate::fs::disk::DiskIo;
use crate::fs::ext2::{
    image_write::{replace, ReplaceError},
    Ext2Fs,
};
use crate::fs::vfs::{FileSystem, FsError};
use crate::fs::write_contract::{MountAccess, PublishFailure};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const BLOCK: usize = 1024;
const SECTOR: usize = 512;
const STATE: usize = BLOCK + 58;
const OLD: [u8; 400] = [0x55; 400];
const NEW: [u8; 400] = [0xaa; 400];

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let output = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(output.status.success());
        Self(PathBuf::from(
            String::from_utf8(output.stdout).unwrap().trim_end(),
        ))
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn check(path: &Path) {
    run(Command::new("e2fsck").args(["-fn"]).arg(path));
}

fn le32(raw: &[u8], at: usize) -> usize {
    u32::from_le_bytes(raw[at..at + 4].try_into().unwrap()) as usize
}

struct Fixture {
    path: PathBuf,
    raw: Vec<u8>,
    payload: usize,
    inode: usize,
    other: usize,
    root: usize,
    bitmap: usize,
    inode_bitmap: usize,
}

impl Fixture {
    fn new(temp: &Temp) -> Self {
        let src = temp.path("tree");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("note.txt"), OLD).unwrap();
        fs::write(src.join("other.txt"), b"untouched").unwrap();
        let path = temp.path("base.img");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(2 * 1024 * 1024).unwrap();
        run(Command::new("mke2fs")
            .args([
                "-q", "-t", "ext2", "-b", "1024", "-I", "128", "-N", "128", "-O", "none", "-d",
            ])
            .arg(&src)
            .arg(&path));
        // Discover the payload block independently via e2fsprogs.
        let debug = |command: &str| run(Command::new("debugfs").args(["-R", command]).arg(&path));
        let payload = debug("blocks /note.txt").trim().parse::<usize>().unwrap() * BLOCK;
        let raw = fs::read(&path).unwrap();
        let table = le32(&raw, 2 * BLOCK + 8) * BLOCK;
        let inode = |name: &str| {
            let output = debug(&format!("stat /{name}"));
            let n = output
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<usize>()
                .unwrap();
            table + (n - 1) * 128
        };
        let note = inode("note.txt");
        let other = inode("other.txt");
        let root = le32(&raw, table + 128 + 40) * BLOCK;
        let bitmap = le32(&raw, 2 * BLOCK) * BLOCK;
        let inode_bitmap = le32(&raw, 2 * BLOCK + 4) * BLOCK;
        // Include nonzero slack in both sectors to catch accidental writes.
        file.write_all_at(&[0x79; BLOCK - OLD.len()], (payload + OLD.len()) as u64)
            .unwrap();
        file.sync_all().unwrap();
        check(&path);
        assert_eq!(read_note(&path), OLD);
        Self {
            raw: fs::read(&path).unwrap(),
            path,
            payload,
            inode: note,
            other,
            root,
            bitmap,
            inode_bitmap,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Flush,
    Write(u64),
}
#[derive(Clone, Copy, Debug)]
enum Persist {
    None,
    Prefix,
    All,
}
impl Persist {
    fn bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::Prefix => SECTOR / 2,
            Self::All => SECTOR,
        }
    }
}

struct Disk {
    file: File,
    actions: Vec<Action>,
    pending: Option<(u64, [u8; SECTOR])>,
    fault: Option<(usize, Persist)>,
    fail_read: Option<u64>,
    no_flush: bool,
    sector_size: usize,
    ro: bool,
}

impl Disk {
    fn new(file: File) -> Self {
        assert!(file.metadata().unwrap().is_file());
        Self {
            file,
            actions: Vec::new(),
            pending: None,
            fault: None,
            fail_read: None,
            no_flush: false,
            sector_size: SECTOR,
            ro: false,
        }
    }
    fn persist(&mut self, mode: Persist) -> Result<(), FsError> {
        if let Some((lba, bytes)) = self.pending.take() {
            self.file
                .write_all_at(&bytes[..mode.bytes()], lba * SECTOR as u64)
                .map_err(|_| FsError::IoError)?;
        }
        self.file.sync_all().map_err(|_| FsError::IoError)
    }
    fn record(&mut self, action: Action) -> Result<(), FsError> {
        self.actions.push(action);
        if let Some((cut, mode)) = self.fault {
            assert!(self.actions.len() <= cut, "I/O after failure");
            if self.actions.len() == cut {
                self.persist(mode)?;
                return Err(FsError::IoError);
            }
        }
        Ok(())
    }
}

impl DiskIo for Disk {
    fn read(&mut self, lba: u64, out: &mut [u8]) -> Result<(), FsError> {
        assert!(self.actions.is_empty(), "reads must precede publication");
        if self.fail_read == Some(lba) {
            return Err(FsError::IoError);
        }
        self.file
            .read_exact_at(out, lba * SECTOR as u64)
            .map_err(|_| FsError::IoError)
    }
    fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), FsError> {
        assert!(self.pending.is_none());
        self.pending = Some((lba, data.try_into().unwrap()));
        self.record(Action::Write(lba))
    }
    fn flush(&mut self) -> Result<(), FsError> {
        self.record(Action::Flush)?;
        if self.no_flush {
            return Err(FsError::NotSupported);
        }
        self.persist(Persist::All)
    }
    fn sector_size(&self) -> usize {
        self.sector_size
    }
    fn is_read_only(&self) -> bool {
        self.ro
    }
}

fn read_note(path: &Path) -> [u8; OLD.len()] {
    let mut fs = Ext2Fs::new(Box::new(Disk::new(File::open(path).unwrap()))).unwrap();
    fs.mount().unwrap();
    let mut file = fs.open("/note.txt").unwrap();
    let mut data = [0; OLD.len()];
    assert_eq!(file.read(&mut data).unwrap(), data.len());
    assert_eq!(file.read(&mut [0]).unwrap(), 0);
    data
}

fn writable(path: &Path) -> Disk {
    Disk::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap(),
    )
}

#[test]
#[ignore = "requires e2fsprogs; run make ext2-image-write-test"]
fn publication_and_interruptions() {
    let temp = Temp::new();
    let fix = Fixture::new(&temp);
    let copy = temp.path("copy.img");
    let order = [
        Action::Flush,
        Action::Write(2),
        Action::Flush,
        Action::Write((fix.payload / SECTOR) as u64),
        Action::Flush,
        Action::Write(2),
        Action::Flush,
    ];
    for fault in std::iter::once(None).chain((1..=7).flat_map(|cut| {
        [Persist::None, Persist::Prefix, Persist::All].map(move |mode| Some((cut, mode)))
    })) {
        fs::copy(&fix.path, &copy).unwrap();
        let mut disk = writable(&copy);
        disk.fault = fault;
        let result = replace(
            &mut disk,
            fix.raw.len() as u64,
            MountAccess::ReadWrite,
            "note.txt",
            &NEW,
        );
        let (steps, clean, payload_bytes) = match fault {
            None => {
                assert_eq!(result, Ok(()));
                (7, true, NEW.len())
            }
            Some((step, mode)) => {
                let err = FsError::IoError;
                assert_eq!(
                    result,
                    Err(match step {
                        1 => ReplaceError::Rejected(err),
                        2 | 3 => ReplaceError::Publication(PublishFailure::Unpublished(err)),
                        4 | 5 => ReplaceError::Publication(PublishFailure::Unknown(err)),
                        _ => ReplaceError::Publication(PublishFailure::Published(err)),
                    }),
                    "{fault:?}"
                );
                match step {
                    1 => (step, true, 0),
                    2 | 3 => (step, mode.bytes() == 0, 0),
                    4 | 5 => (step, false, mode.bytes().min(NEW.len())),
                    _ => (step, mode.bytes() != 0, NEW.len()),
                }
            }
        };
        assert_eq!(disk.actions, order[..steps], "{fault:?}");
        drop(disk);
        let mut expected = fix.raw.clone();
        expected[STATE] = u8::from(clean);
        expected[fix.payload..fix.payload + payload_bytes].copy_from_slice(&NEW[..payload_bytes]);
        assert!(
            fs::read(&copy).unwrap() == expected,
            "unexpected writes: {fault:?}"
        );
        assert_eq!(
            read_note(&copy),
            &expected[fix.payload..fix.payload + OLD.len()],
            "{fault:?}"
        );
        check(&copy);
        assert!(
            fs::read(&copy).unwrap() == expected,
            "checker wrote to image"
        );
        if !clean {
            let mut disk = writable(&copy);
            assert_eq!(
                replace(
                    &mut disk,
                    fix.raw.len() as u64,
                    MountAccess::ReadWrite,
                    "note.txt",
                    &NEW
                ),
                Err(ReplaceError::Rejected(FsError::NotSupported)),
                "dirty retry {fault:?}"
            );
            assert!(disk.actions.is_empty());
        }
    }
    assert!(fs::read(&fix.path).unwrap() == fix.raw);
}

#[test]
#[ignore = "requires e2fsprogs; run make ext2-image-write-test"]
fn rejects_unsafe_images_without_writing() {
    let temp = Temp::new();
    let fix = Fixture::new(&temp);
    let copy = temp.path("rejected.img");
    let payload = (fix.payload / BLOCK) as u32;
    let note_bit = (fix.inode - le32(&fix.raw, 2 * BLOCK + 8) * BLOCK) / 128;
    let mut clear_inode = fix.raw[fix.inode_bitmap + note_bit / 8];
    clear_inode &= !(1 << (note_bit % 8));
    let block_bit = payload as usize - 1;
    let clear_block = fix.raw[fix.bitmap + block_bit / 8] & !(1 << (block_bit % 8));
    let faults: &[(&str, usize, &[u8], FsError)] = &[
        ("dirty", STATE, &[0], FsError::NotSupported),
        ("error state", STATE, &[3], FsError::NotSupported),
        ("journal", BLOCK + 92, &[4], FsError::NotSupported),
        ("unknown compat", BLOCK + 95, &[0x80], FsError::NotSupported),
        ("needs recovery", BLOCK + 96, &[4], FsError::NotSupported),
        ("extents", BLOCK + 96, &[0x40], FsError::NotSupported),
        (
            "unknown incompat",
            BLOCK + 99,
            &[0x80],
            FsError::NotSupported,
        ),
        (
            "unknown ro-compat",
            BLOCK + 103,
            &[0x80],
            FsError::NotSupported,
        ),
        ("orphan list", BLOCK + 232, &[12], FsError::NotSupported),
        (
            "second group",
            BLOCK + 32,
            &1024u32.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "wrong block count",
            BLOCK + 4,
            &u32::MAX.to_le_bytes(),
            FsError::NotSupported,
        ),
        ("wrong super count", BLOCK + 12, &[0], FsError::NotSupported),
        (
            "wrong group count",
            2 * BLOCK + 14,
            &[0],
            FsError::NotSupported,
        ),
        (
            "bitmap aliases payload",
            2 * BLOCK,
            &payload.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "inode table past end",
            2 * BLOCK + 8,
            &2047u32.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "free payload block",
            fix.bitmap + block_bit / 8,
            &[clear_block],
            FsError::NotSupported,
        ),
        (
            "free allocated inode",
            fix.inode_bitmap + note_bit / 8,
            &[clear_inode],
            FsError::NotSupported,
        ),
        ("lost block", fix.bitmap + 100, &[1], FsError::NotSupported),
        (
            "metadata pointer",
            fix.inode + 40,
            &1u32.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "duplicate ownership",
            fix.other + 40,
            &payload.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "sparse pointer",
            fix.inode + 40,
            &[0; 4],
            FsError::NotSupported,
        ),
        (
            "out of bounds pointer",
            fix.inode + 40,
            &2048u32.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "indirect pointer",
            fix.other + 88,
            &payload.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "ACL pointer",
            fix.other + 104,
            &payload.to_le_bytes(),
            FsError::NotSupported,
        ),
        (
            "immutable flag",
            fix.inode + 32,
            &[0x10],
            FsError::NotSupported,
        ),
        (
            "wrong mode",
            fix.inode,
            &0o100444u16.to_le_bytes(),
            FsError::PermissionDenied,
        ),
        ("hard link", fix.inode + 26, &[2], FsError::NotSupported),
        (
            "truncated dirent",
            fix.root + 4,
            &[0; 2],
            FsError::NotSupported,
        ),
        ("wrong parent", fix.root + 12, &[3], FsError::NotSupported),
    ];
    for &(label, off, bytes, error) in faults {
        let mut baseline = fix.raw.clone();
        assert_ne!(
            &baseline[off..off + bytes.len()],
            bytes,
            "no corruption: {label}"
        );
        baseline[off..off + bytes.len()].copy_from_slice(bytes);
        fs::write(&copy, &baseline).unwrap();
        let mut disk = writable(&copy);
        assert_eq!(
            replace(
                &mut disk,
                baseline.len() as u64,
                MountAccess::ReadWrite,
                "note.txt",
                &NEW
            ),
            Err(ReplaceError::Rejected(error)),
            "{label}"
        );
        assert!(disk.actions.is_empty(), "{label}");
        assert!(fs::read(&copy).unwrap() == baseline, "{label}");
    }
    fs::copy(&fix.path, &copy).unwrap();
    let size = fix.raw.len() as u64;
    let rw = MountAccess::ReadWrite;
    for case in 0..10 {
        let mut disk = writable(&copy);
        let (size, access, name, data, error) = match case {
            0 => (
                size,
                MountAccess::ReadOnly,
                "note.txt",
                &NEW[..],
                FsError::ReadOnly,
            ),
            1 => {
                disk.ro = true;
                (size, rw, "note.txt", &NEW[..], FsError::ReadOnly)
            }
            2 => {
                disk.sector_size = 4096;
                (size, rw, "note.txt", &NEW[..], FsError::NotSupported)
            }
            3 => (size - 1, rw, "note.txt", &NEW[..], FsError::NotSupported),
            4 => (size + 512, rw, "note.txt", &NEW[..], FsError::NotSupported),
            5 => (size, rw, "NOTE.TXT", &NEW[..], FsError::NotFound),
            6 => (size, rw, "dir/note.txt", &NEW[..], FsError::NotSupported),
            7 => (size, rw, "note.txt", &NEW[..399], FsError::NotSupported),
            8 => {
                disk.no_flush = true;
                (size, rw, "note.txt", &NEW[..], FsError::NotSupported)
            }
            _ => {
                disk.fail_read = Some((fix.payload / SECTOR) as u64);
                (size, rw, "note.txt", &NEW[..], FsError::IoError)
            }
        };
        assert_eq!(
            replace(&mut disk, size, access, name, data),
            Err(ReplaceError::Rejected(error)),
            "case {case}"
        );
        assert_eq!(
            disk.actions,
            if case == 8 { &[Action::Flush][..] } else { &[] }
        );
        assert!(fs::read(&copy).unwrap() == fix.raw);
    }
    check(&copy);
}
