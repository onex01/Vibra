// sync — записать отложенные данные на носитель.
//
// FAT32 пишет инкрементально, но перед выключением или выдёргиванием
// носителя полезно явно попросить ФС сбросить метаданные. Заодно
// сохраняются boot- и shell-логи.

use super::CmdResult;
use crate::framebuffer::{Console, COLOR_GREEN, COLOR_YELLOW};

pub fn run(_args: &[&str], console: &mut Console) -> CmdResult {
    console.print_colored("Syncing filesystems...\n", COLOR_YELLOW);
    if flush_storage("sync", console) {
        console.print_colored("sync: done\n", COLOR_GREEN);
    } else {
        console.print_colored("sync: completed with errors\n", crate::framebuffer::COLOR_RED);
    }
    CmdResult::Ok
}

/// Attempt every writable mount and the independent log sink, even if one fails.
pub(super) fn flush_storage(command: &str, console: &mut Console) -> bool {
    let mut ok = true;
    for (path, _name, readonly) in crate::fs::mount_entries() {
        if readonly {
            continue;
        }
        if let Err(error) = crate::fs::vfs_sync(&path) {
            console.print_colored(&alloc::format!("{command}: {path}: {error}\n"), crate::framebuffer::COLOR_RED);
            ok = false;
        }
    }

    // Логи живут отдельно от VFS-таблицы: сбрасываем их всегда.
    if let Err(error) = crate::boot_log::checkpoint_now() {
        console.print_colored(&alloc::format!("{command}: {error}\n"), crate::framebuffer::COLOR_RED);
        ok = false;
    }
    ok
}
