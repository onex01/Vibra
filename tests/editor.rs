//! make edit-test — настоящие команды, VFS, RamFS и FAT32. Подменены часы и терминал.
extern crate alloc;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
pub use std::println;

#[path = "../kernel/src/random.rs"]
pub mod random;

#[path = "../kernel/src/commands/edit.rs"]
mod edit;
mod net { pub fn poll_recv_once() {} pub mod netlog { pub fn poll() {} } pub mod profile { include!("../kernel/src/net/profile.rs"); } }
#[path = "../kernel/src/fs/mod.rs"]
pub mod fs;
#[path = "host/memdisk.rs"]
mod memdisk;
#[path = "../kernel/src/commands/mount.rs"]
mod mount;
pub enum CmdResult {
    Ok,
}

mod timer {
    pub struct WallTime { pub unix: u64 }
    pub fn wall_clock() -> Option<WallTime> { None }
    pub struct Clock {
        pub rtc: Option<Rtc>,
    }
    pub struct Rtc {
        pub year: u16,
        pub month: u8,
        pub day: u8,
        pub hour: u8,
        pub minute: u8,
        pub second: u8,
    }
    pub fn clock_info() -> Clock {
        Clock { rtc: None }
    }
    pub fn uptime_ms() -> u64 {
        100
    }
}

mod framebuffer {
    pub const COLOR_RED: u32 = 1;
    pub const COLOR_GREEN: u32 = 2;
    pub const COLOR_YELLOW: u32 = 3;
    pub const COLOR_CYAN: u32 = 4;
    pub const COLOR_DARK_GRAY: u32 = 5;
    #[derive(Default)]
    pub struct Console(pub String);
    impl Console {
        pub fn print(&mut self, s: &str) {
            self.0.push_str(s);
        }
        pub fn print_colored(&mut self, s: &str, _: u32) {
            self.print(s);
        }
        pub fn put_char(&mut self, ch: char) {
            self.0.push(ch);
        }
        pub fn fb_rows(&self) -> usize {
            10
        }
        pub fn fb_cols(&self) -> usize {
            80
        }
        pub fn clear(&mut self) {
            self.0.push('\n');
        }
        pub fn set_cursor_position(&mut self, x: usize, y: usize) {
            assert!(x < self.fb_cols() && y < self.fb_rows());
        }
        pub fn reset_cursor_blink(&mut self) {}
        pub fn draw_block_cursor(&mut self) {}
        pub fn update_cursor_blink(&mut self) {
            super::INPUT.with_borrow(|q| assert!(!q.is_empty(), "editor did not exit"));
            self.print("[idle]");
        }
    }
}

mod keyboard {
    #[derive(Clone, Copy, PartialEq, Debug)]
    pub enum Key {
        Char(char),
        Enter,
        Backspace,
        Tab,
        Left,
        Right,
        Up,
        Down,
        Delete,
        Home,
        End,
        PageUp,
        PageDown,
        WordLeft,
        WordRight,
    }
    pub fn poll_key() -> Option<Key> {
        super::PENDING.with_borrow_mut(|q| q.pop_front())
    }
    pub fn push_back(key: Key) {
        super::PENDING.with_borrow_mut(|q| q.push_back(key));
    }
}
mod serial {
    pub fn poll_key() -> Option<super::Key> {
        if let Some(action) = super::ON_POLL.take() {
            action();
        }
        super::INPUT.with_borrow_mut(|q| q.pop_front().flatten())
    }
}
use framebuffer::Console;
use keyboard::Key::{self, *};
use memdisk::MemDisk;
const SAVE: Key = Char('\x0f');
const EXIT: Key = Char('\x18');
thread_local! {
    static INPUT: RefCell<VecDeque<Option<Key>>> = RefCell::default();
    static PENDING: RefCell<VecDeque<Key>> = RefCell::default();
    static CANCEL: Cell<bool> = const { Cell::new(false) };
    static ON_POLL: Cell<Option<fn()>> = const { Cell::new(None) };
}
fn reset_cancel() {
    CANCEL.set(false);
}
fn poll_cancel() -> bool {
    if let Some(key) = serial::poll_key().or_else(keyboard::poll_key) {
        if matches!(key, Char('\x03' | '\x1a')) {
            CANCEL.set(true);
        } else {
            PENDING.with_borrow_mut(|q| q.push_back(key));
        }
    }
    CANCEL.get()
}

fn run(path: &str, keys: &[Key]) -> String {
    reset_cancel();
    INPUT.with_borrow_mut(|q| q.extend(keys.iter().copied().map(Some)));
    let mut console = Console::default();
    edit::run(&[path], &mut console);
    INPUT.with_borrow(|q| assert!(q.is_empty(), "unexpected early exit: {}", console.0));
    PENDING.with_borrow(|q| assert!(q.is_empty()));
    console.0
}
fn ram(path: &str) {
    use fs::FileSystem;
    let mut ram = fs::RamFs::new();
    ram.mount().unwrap();
    fs::mount_fs(path, Box::new(ram), false).unwrap();
}

#[test]
fn oversize_rejected_before_open() {
    let disk = MemDisk::fat32();
    {
        // Увеличиваем кластер до 32 КиБ при той же FAT на 126 кластеров.
        let mut state = disk.0.lock().unwrap();
        let sectors = 2 + 126 * 64u32;
        state.image.resize(sectors as usize * 512, 0);
        state.image[13] = 64;
        state.image[32..36].copy_from_slice(&sectors.to_le_bytes());
    }
    fs::mount_fat32_rw("/large", Box::new(disk.clone())).unwrap();
    let reads = || disk.0.lock().unwrap().reads;
    for size in [256 * 1024 + 1, 300 * 1024, 3 * 1024 * 1024] {
        let data = vec![b'a'; size];
        fs::write_file("/large/test", &data).unwrap();
        let before = disk.snapshot();
        let initial = reads();
        assert_eq!(fs::vfs_stat("/large/test").unwrap().size, size);
        let after_stat = reads();
        assert!(run("/large/test", &[]).contains("file too large"));
        assert_eq!(reads() - after_stat, after_stat - initial);
        assert!(disk.snapshot() == before);
    }
}

#[test]
fn unsupported_and_cancelled_reads_never_start_editing() {
    ram("/bad");
    assert!(run("/bad", &[]).contains("not a regular file"));
    assert!(run("/bad/missing/name", &[]).contains("not found"));
    for bytes in [b"a\0b", b"a\xffb", b"a\x1bb", b"a\r\n"] {
        fs::write_file("/bad/test", bytes).unwrap();
        let cancel = bytes == b"a\r\n";
        let out = run("/bad/test", if cancel { &[Char('\x03')] } else { &[] });
        assert!(out.contains(if cancel { "cancelled" } else { "unsupported" }));
        assert_eq!(fs::read_file("/bad/test").unwrap(), bytes);
    }
    fs::write_file("/bad/test", b"a\rb\n").unwrap();
    assert!(run("/bad/test", &[]).contains("unsupported mix"));
    assert_eq!(fs::read_file("/bad/test").unwrap(), b"a\rb\n");
}

#[test]
fn no_creation_until_save_and_delayed_discard() {
    ram("/new");
    let path = "/new/note";
    run(path, &[EXIT]);
    assert_eq!(fs::vfs_stat(path).unwrap_err(), fs::FsError::NotFound);
    INPUT.with_borrow_mut(|q| q.extend([Some(Char('z')), Some(EXIT), None]));
    assert!(run(path, &[EXIT]).contains("[idle]"));
    assert_eq!(fs::vfs_stat(path).unwrap_err(), fs::FsError::NotFound);
    run(path, &[SAVE, Char('a'), EXIT, Char('b'), EXIT, SAVE, EXIT]);
    assert_eq!(fs::read_file(path).unwrap(), b"ab");
}

#[test]
fn concurrent_create_never_becomes_replace() {
    ram("/race");
    const PATH: &str = "/race/test";
    ON_POLL.set(Some(|| fs::write_new_file(PATH, b"other").unwrap()));
    let out = run(PATH, &[Char('a'), SAVE, SAVE, EXIT, EXIT]);
    assert_eq!(out.matches("save failed").count(), 2);
    assert_eq!(fs::read_file(PATH).unwrap(), b"other");
}

#[test]
fn premature_eof_and_unexpected_tail_are_read_errors() {
    ram("/change");
    const PATH: &str = "/change/note";
    // RamFsFile читает по пути: меняем длину между file.size() и file.read().
    fs::write_file(PATH, b"abc").unwrap();
    ON_POLL.set(Some(|| fs::write_file(PATH, b"a").unwrap()));
    assert!(run(PATH, &[]).contains("incomplete file"));
    ON_POLL.set(Some(|| fs::write_file(PATH, b"abcd").unwrap()));
    assert!(run(PATH, &[]).contains("size mismatch"));
    assert_eq!(fs::read_file(PATH).unwrap(), b"abcd");
}

#[test]
fn relative_path_and_ctrl_c_do_not_redirect_or_discard_edits() {
    ram("/base");
    fs::set_current_dir("/base");
    ON_POLL.set(Some(|| fs::set_current_dir("/")));
    let out = run("./x/../note", &[Char('a'), Char('\x03'), SAVE, EXIT]);
    assert!(out.contains("unsaved changes"));
    assert_eq!(fs::read_file("/base/note").unwrap(), b"a");
}

#[test]
fn fat_error_after_first_chunk_does_not_expose_partial_buffer() {
    let disk = MemDisk::fat32();
    fs::mount_fat32_rw("/partial", Box::new(disk.clone())).unwrap();
    let path = "/partial/note";
    fs::write_file(path, &[b'a'; 20 * 1024]).unwrap();
    let before = disk.snapshot();
    disk.0.lock().unwrap().fail_read = Some(3 + 16 * 1024 / 512);
    assert!(run(path, &[]).contains("read failed"));
    assert!(disk.snapshot() == before);
}

#[test]
fn utf8_crlf_and_bom_survive_cursor_and_line_edits() {
    ram("/utf");
    let path = "/utf/note";
    fs::write_file(path, "\u{feff}я😄\r\nдве\nend".as_bytes()).unwrap();
    run(
        path,
        &[
            Backspace,
            Right,
            Down,
            Up,
            Delete,
            End,
            Right,
            Backspace,
            Enter,
            PageDown,
            Char('\x0b'),
            PageUp,
            WordRight,
            WordLeft,
            Home,
            Char('ю'),
            Left,
            Char('а'),
            SAVE,
            EXIT,
        ],
    );
    assert_eq!(
        fs::read_file(path).unwrap(),
        "\u{feff}аюя\r\nдве".as_bytes()
    );
}

#[test]
fn inserts_are_indivisible_at_limit() {
    ram("/limit");
    let path = "/limit/test";
    let mut data = vec![b'x'; 256 * 1024 - 1];
    data[..2].copy_from_slice(b"\r\n");
    fs::write_file(path, &data).unwrap();
    let out = run(
        path,
        &[Tab, Char('я'), Enter, Char('a'), Char('z'), SAVE, EXIT],
    );
    assert_eq!(out.matches("buffer is full").count(), 4);
    data.insert(0, b'a');
    assert_eq!(fs::read_file(path).unwrap(), data);
}

#[test]
fn linux_mount_and_fat_failures() {
    let disk = MemDisk::fat32();
    {
        let mut manager = fs::get_disk_manager().lock();
        let shared = manager.register_disk(0xED17, 128, false, Box::new(disk.clone())).unwrap();
        manager.add_entry(fs::disk_manager::DiskEntry {
            name: "sdb1".into(), kind: "partition", sectors: 128, offset: 0,
            fs_type: "fat32", driver: "ram", model: String::new(), serial: String::new(),
            sector_size: 512, label: "TEST".into(), disk: shared,
        });
    }
    let mut console = Console::default();
    mount::run(&[], &mut console);
    assert!(console.0.contains("sdb1"));
    for kind in ["ext4", "ntfs", "exfat", "iso9660"] {
        let mut out = Console::default();
        mount::run(&["/unsupported", kind, "sdb1", "rw"], &mut out);
        assert!(out.0.contains("FAILED") && !fs::is_mounted("/unsupported"));
    }
    mount::run(&["/bylabel", "auto", "LABEL=TEST"], &mut console);
    assert!(fs::is_mounted("/bylabel"));
    mount::run(&["/tmp", "ramfs"], &mut console);
    assert!(fs::is_mounted("/tmp"));
    mount::run(&["/dev/sdb1", "/ro"], &mut console);
    assert_eq!(
        fs::write_file("/ro/note", b"test"),
        Err(fs::FsError::ReadOnly)
    );
    mount::run(&["/dev/sdb1", "/rw", "rw"], &mut console);
    assert!(!fs::is_mounted("/rw") && console.0.contains("Resource busy"));
    fs::vfs_unmount("/ro").unwrap();
    fs::vfs_unmount("/bylabel").unwrap();
    mount::run(&["/dev/sdb1", "/rw", "rw"], &mut console);
    assert!(fs::is_mounted("/rw"));
    let path = "/rw/note";
    fs::write_file(path, b"hello").unwrap();
    let before = disk.snapshot();
    for sector in [2, 3] {
        disk.0.lock().unwrap().fail_read = Some(sector);
        assert!(run(path, &[]).contains("I/O error"));
        assert!(disk.snapshot() == before);
    }
    disk.0.lock().unwrap().fail_read = None;
    run(path, &[SAVE, EXIT]);
    assert!(disk.snapshot() == before);
    disk.0.lock().unwrap().fail_write = Some(4);
    let out = run(path, &[Char('a'), SAVE, EXIT, EXIT]);
    assert!(out.contains("save failed") && out.contains("unsaved changes"));
    assert_eq!(fs::read_file(path), Err(fs::FsError::IoError));
    // A staged allocation may have reached FAT before the failed data write.
    // The old directory entry must not be republished on that registration.
    assert!(disk.snapshot()[1024..1536] == before[1024..1536]);
}
