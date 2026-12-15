// reboot — перезагрузка.
//
// Раньше команда сразу писала в 0x92 и 0x64/0xFE. На реальном железе этого
// недостаточно: часть чипсетов требует FADT RESET_REG или 0xCF9, а i8042
// может быть занят. Теперь используется общий ACPI-reset с несколькими
// fallback-путями, а последним средством остаётся triple fault.

use super::CmdResult;
use crate::framebuffer::{Console, COLOR_RED, COLOR_YELLOW};

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    console.print_colored("Rebooting...\n", COLOR_YELLOW);
    if !super::sync::flush_storage("reboot", console) && !args.contains(&"-f") {
        console.print_colored("Reboot cancelled. Retry or use reboot -f.\n", COLOR_RED);
        return CmdResult::Ok;
    }

    if let Err(error) = crate::acpi::power::reset() {
        console.print_colored("ACPI reset failed: ", COLOR_RED);
        console.print(error);
        console.print_colored("; falling back to triple fault\n", COLOR_RED);
    }

    // Последний шанс перезагрузить машину: загружаем пустой IDT и вызываем
    // #GP → double fault → triple fault. Это лучше вечного hlt.
    unsafe {
        let idt = [0u8; 10];
        core::arch::asm!("lidt [{}]", in(reg) &idt, options(readonly, nostack));
        core::arch::asm!("int3", options(nostack));
    }

    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)); }
    }
}
