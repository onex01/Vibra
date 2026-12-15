use super::CmdResult;
use crate::framebuffer::Console;

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    super::transfer::run(args, console, false)
}
