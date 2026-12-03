use super::CmdResult;
use crate::framebuffer::{Console, COLOR_GREEN, COLOR_RED};
use alloc::format;
use crate::fs;

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    let Some(name) = args.first() else {
        console.print_colored("Usage: touch <filename>\n", COLOR_RED);
        return CmdResult::Ok;
    };
    match fs::touch_file(name) {
        Ok(true) => { console.print_colored("Created: ", COLOR_GREEN); console.print(name); console.put_char('\n'); }
        Ok(false) => { console.print("Unchanged: "); console.print(name); console.put_char('\n'); }
        Err(e) => { console.print_colored("Error: ", COLOR_RED); console.print(&format!("{}", e)); console.put_char('\n'); }
    }
    CmdResult::Ok
}
