use super::CmdResult;
use crate::framebuffer::{Console, COLOR_GREEN};
use crate::fs;
use alloc::format;

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    if args.is_empty() {
        // Показать текущее имя хоста
        match fs::settings::read_hostname() {
            Ok(host) => { console.print(&host); console.put_char('\n'); }
            Err(error) => console.print(&format!("hostname failed {error}\n")),
        }
    } else {
        // Установить новое имя хоста
        let new_hostname = args[0];
        if args.len() != 1 || fs::settings::Settings::new(new_hostname, crate::net::dns::server()).is_err() {
            console.print("hostname: expected one ASCII label of 1-63 letters, digits or internal hyphens\n");
            return CmdResult::Ok;
        }
        match fs::write_file(fs::settings::HOST_PATH, format!("{new_hostname}\n").as_bytes()) {
            Ok(()) => {
                console.print_colored("Hostname set to: ", COLOR_GREEN);
                console.print(new_hostname);
                console.put_char('\n');
            }
            Err(e) => {
                console.print_colored("hostname: error setting hostname: ", crate::framebuffer::COLOR_RED);
                console.print(&format!("{:?}", e));
                console.put_char('\n');
            }
        }
    }
    CmdResult::Ok
}
