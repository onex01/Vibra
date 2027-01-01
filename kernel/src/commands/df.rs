use super::CmdResult;
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_DARK_GRAY, COLOR_GREEN, COLOR_RED, COLOR_WHITE, COLOR_YELLOW};
use alloc::format;

/// FAT32 capacity is counted from the active FAT. RAM usage is reported
/// separately because the shared heap is not a filesystem allocation map.
pub fn run(_args: &[&str], console: &mut Console) -> CmdResult {
    let mem = crate::memory::meminfo();

    console.print_colored(
        "FILESYSTEM   SIZE        USED        AVAIL       USE%  MODE  MOUNT\n",
        COLOR_CYAN,
    );
    console.print_colored(
        "----------   ----------  ----------  ----------  ----  ----  ----------\n",
        COLOR_DARK_GRAY,
    );

    let entries = crate::fs::mount_entries();
    if entries.is_empty() {
        console.print_colored("  No filesystems mounted\n", COLOR_RED);
        return CmdResult::Ok;
    }

    for (path, fs_name, readonly) in entries {
        if crate::poll_cancel() { return CmdResult::Ok; }
        let (size, used, avail, pct) = match crate::fs::allocation_report(&path, false) {
            Ok(r) => {
                let total = u64::from(r.total - r.bad) * u64::from(r.unit_bytes);
                let free = u64::from(r.free) * u64::from(r.unit_bytes);
                let used = total - free;
                (crate::memory::format_bytes(total), crate::memory::format_bytes(used),
                    crate::memory::format_bytes(free), format!("{}%", used * 100 / total.max(1)))
            }
            Err(crate::fs::FsError::Cancelled) => return CmdResult::Ok,
            Err(error) => {
                if error != crate::fs::FsError::NotSupported {
                    console.print_colored(&format!("df: {path}: {error}\n"), COLOR_RED);
                }
                ("-".into(), "-".into(), "-".into(), "-".into())
            }
        };

        console.print(&format!("{:<12} ", fs_name));
        console.print(&format!("{:<11} ", size));
        console.print(&format!("{:<11} ", used));
        console.print(&format!("{:<11} ", avail));
        console.print(&format!("{:<5} ", pct));
        if readonly {
            console.print_colored("ro    ", COLOR_YELLOW);
        } else {
            console.print_colored("rw    ", COLOR_GREEN);
        }
        console.print(&path);
        console.put_char('\n');
    }

    console.put_char('\n');
    console.print_colored("Physical RAM: ", COLOR_WHITE);
    console.print(&crate::memory::format_pair(mem.used_bytes, mem.total_bytes));
    console.print(" (");
    console.print_num(mem.used_percent() as usize);
    console.print("%)\n");
    console.print_colored(
        "Block devices: `disks`. Mount: `mount <path> auto <dev>`.\n",
        COLOR_DARK_GRAY,
    );

    CmdResult::Ok
}

/// Read-only consistency report, including clusters unreachable from the root.
pub fn fsck(args: &[&str], console: &mut Console) -> CmdResult {
    let [path] = args else {
        console.print("Usage: fsck <fat32-mount>\n");
        return CmdResult::Ok;
    };
    match crate::fs::allocation_report(path, true) {
        Ok(r) => {
            console.print(&format!("FAT32 clusters={} bytes/cluster={} free={} bad={}\n",
                r.total, r.unit_bytes, r.free, r.bad));
            if let Some(n) = r.orphans {
                console.print_colored(&format!("Unreferenced clusters={}\n", n),
                    if n == 0 { COLOR_GREEN } else { COLOR_YELLOW });
            }
            match r.free_hint {
                Some(n) if n == r.free => console.print("FSInfo free count matches FAT\n"),
                Some(n) => console.print_colored(&format!("FSInfo mismatch: hinted {n}, counted {}\n", r.free), COLOR_YELLOW),
                None => console.print("FSInfo free count unavailable\n"),
            }
        }
        Err(e) => console.print_colored(&format!("fsck: {path}: {e}\n"), COLOR_RED),
    }
    CmdResult::Ok
}
