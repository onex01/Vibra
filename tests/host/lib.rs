//! Хостовый стенд. Файловые системы и команды компилируются из исходников ядра.
#![cfg(test)]

extern crate alloc;
use std::cell::Cell;
pub use std::println;

mod file_operations;
#[path = "../../kernel/src/fs/mod.rs"]
pub mod fs;
#[path = "../log_policy.rs"]
mod log_policy;
mod memdisk;
#[path = "../mount_args.rs"]
mod mount_args;
#[path = "../../kernel/src/commands/mv.rs"]
mod mv;
#[path = "../../kernel/src/commands/touch.rs"]
mod touch;

pub enum CmdResult {
    Ok,
}

mod framebuffer {
    pub const COLOR_GREEN: u32 = 1;
    pub const COLOR_RED: u32 = 2;
    pub const COLOR_YELLOW: u32 = 3;
    #[derive(Default)]
    pub struct Console(pub String);
    impl Console {
        pub fn print(&mut self, text: &str) {
            self.0.push_str(text)
        }
        pub fn print_colored(&mut self, text: &str, _: u32) {
            self.print(text)
        }
        pub fn put_char(&mut self, c: char) {
            self.0.push(c)
        }
    }
}

mod timer {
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
        Clock {
            rtc: Some(Rtc {
                year: 2026,
                month: 5,
                day: 1,
                hour: 12,
                minute: 0,
                second: 0,
            }),
        }
    }
    pub fn uptime_ms() -> u64 {
        1234
    }
}

thread_local! { static CANCEL_AFTER: Cell<Option<usize>> = const { Cell::new(None) }; }
fn poll_cancel() -> bool {
    let n = CANCEL_AFTER.get();
    CANCEL_AFTER.set(n.and_then(|v| v.checked_sub(1)));
    n == Some(0)
}
