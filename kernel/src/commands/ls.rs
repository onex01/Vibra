use super::CmdResult;
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_GREEN, COLOR_RED, COLOR_WHITE, COLOR_YELLOW};
use crate::fs;
use crate::timer::rtc::DateTime;
use alloc::format;
use alloc::vec::Vec;

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    let show_all = args
        .iter()
        .any(|a| *a == "-a" || *a == "-la" || *a == "-al");
    let long_format = args
        .iter()
        .any(|a| *a == "-l" || *a == "-la" || *a == "-al");

    // `ls [path...]`: все не-опции — пути. По умолчанию — текущий каталог.
    let cwd = fs::get_current_dir();
    let mut paths: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();
    if paths.is_empty() {
        paths.push(&cwd);
    }

    let multiple = paths.len() > 1;
    for path in &paths {
        if multiple {
            console.print_colored(&format!("\n{}:\n", path), COLOR_CYAN);
        }
        let resolved = fs::resolve_path(&cwd, path);
        if let Err(error) = list_one(console, &resolved, long_format, show_all) {
            console.print_colored(&format!("ls: {path}: {error}\n"), COLOR_RED);
            if error == fs::FsError::Cancelled {
                break;
            }
        }
    }

    CmdResult::Ok
}

fn list_one(
    console: &mut Console,
    path: &str,
    long_format: bool,
    show_all: bool,
) -> Result<(), fs::FsError> {
    if crate::poll_cancel() {
        return Err(fs::FsError::Cancelled);
    }
    let (entries, empty_dir_meta) = match fs::vfs_readdir(path) {
        // Some virtual filesystems return an empty listing for regular files.
        Ok(entries) if entries.is_empty() => {
            let meta = fs::vfs_stat(path)?;
            if meta.file_type != fs::FileType::Directory {
                print_operand(console, path, &meta, long_format);
                return Ok(());
            }
            (entries, Some(meta))
        }
        Ok(entries) => (entries, None),
        Err(fs::FsError::NotADirectory) => {
            let meta = fs::vfs_stat(path)?;
            print_operand(console, path, &meta, long_format);
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if long_format {
        console.print_colored("total ", COLOR_YELLOW);
        console.print_num(entries.len() + if show_all { 2 } else { 0 });
        console.print("\n");

        if show_all {
            let here = empty_dir_meta.or_else(|| fs::vfs_stat(path).ok());
            let parent = fs::vfs_stat(&fs::resolve_path(path, "..")).ok();
            print_long(console, ".", here.as_ref(), None);
            print_long(console, "..", parent.as_ref(), None);
        }
        for entry in &entries {
            if crate::poll_cancel() {
                return Err(fs::FsError::Cancelled);
            }
            let child = format!("{}/{}", path.trim_end_matches('/'), entry.name);
            let meta = match fs::vfs_stat(&child) {
                Ok(meta) => Some(meta),
                Err(fs::FsError::Cancelled) => return Err(fs::FsError::Cancelled),
                Err(_) => None,
            };
            print_long(console, &entry.name, meta.as_ref(), Some(entry));
        }
    } else {
        let mut col = if show_all {
            print_short(console, ".", fs::FileType::Directory);
            print_short(console, "..", fs::FileType::Directory);
            2
        } else {
            0
        };
        for entry in &entries {
            if crate::poll_cancel() {
                console.put_char('\n');
                return Err(fs::FsError::Cancelled);
            }
            print_short(console, &entry.name, entry.file_type);
            col += 1;
            if col >= 4 {
                console.put_char('\n');
                col = 0;
            }
        }
        if col > 0 {
            console.put_char('\n');
        }
    }
    Ok(())
}

fn print_operand(console: &mut Console, path: &str, meta: &fs::FileMetadata, long_format: bool) {
    let name = path.rsplit('/').next().unwrap_or(path);
    if long_format {
        print_long(console, name, Some(meta), None);
    } else {
        print_short(console, name, meta.file_type);
        console.put_char('\n');
    }
}

fn print_short(console: &mut Console, name: &str, file_type: fs::FileType) {
    if file_type == fs::FileType::Directory {
        console.print_colored(name, COLOR_GREEN);
        console.print("/  ");
    } else {
        console.print(name);
        console.print("  ");
    }
}

fn print_long(
    console: &mut Console,
    name: &str,
    meta: Option<&fs::FileMetadata>,
    fallback: Option<&fs::DirEntry>,
) {
    let fields = meta
        .map(|m| (m.file_type, m.permissions, m.size, m.uid, m.gid))
        .or_else(|| fallback.map(|e| (e.file_type, e.permissions, e.size, e.uid, e.gid)));
    // A missing stat result can only leave type unknown for synthetic . and ..,
    // which are directories because the containing directory was listed.
    let file_type = fields.map_or(fs::FileType::Directory, |f| f.0);
    match file_type {
        fs::FileType::Directory => console.print_colored("d", COLOR_GREEN),
        fs::FileType::File => console.print_colored("-", COLOR_WHITE),
        fs::FileType::Symlink => console.print_colored("l", COLOR_CYAN),
        fs::FileType::Device => console.print_colored("c", COLOR_YELLOW),
    }
    if let Some((_, permissions, size, uid, gid)) = fields {
        console.print(&permissions.to_string());
        // VFS does not provide a hard-link count.
        console.print(" ? ");
        print_id(console, uid);
        console.print(" ");
        print_id(console, gid);
        console.print(&format!(" {size:>5} "));
    } else {
        console.print("????????? ? ? ?     ? ");
    }
    // Zero is the VFS sentinel for missing time. A known creation date does
    // not tell us when the file was last modified.
    match meta.map(|m| m.modified).filter(|&unix| unix != 0) {
        Some(unix) => console.print(&DateTime::from_unix(unix).format()),
        None => console.print("                  ?"),
    }
    console.print(" ");
    if file_type == fs::FileType::Directory {
        console.print_colored(name, COLOR_GREEN);
    } else {
        console.print(name);
    }
    console.put_char('\n');
}

fn print_id(console: &mut Console, id: u32) {
    if id == 0 {
        console.print("root");
    } else {
        console.print_num(id as usize);
    }
}
