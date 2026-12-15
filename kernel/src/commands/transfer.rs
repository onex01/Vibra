use super::CmdResult;
use crate::framebuffer::{Console, COLOR_GREEN, COLOR_RED};
use crate::fs::{transfer_paths, TransferOptions};
use alloc::{format, vec::Vec};

pub(super) fn run(args: &[&str], console: &mut Console, moving: bool) -> CmdResult {
    let usage = if moving {
        "Usage: mv [--] <source>... <destination>\n"
    } else {
        "Usage: cp [-r] [--] <source>... <destination>\n"
    };
    let mut options = TransferOptions { moving, recursive: false };
    let mut operands = Vec::new();
    let mut parse_options = true;
    for &arg in args {
        match arg {
            "--" if parse_options => parse_options = false,
            "-r" | "-R" if parse_options && !moving => options.recursive = true,
            _ if parse_options && arg.starts_with('-') && arg != "-" => {
                console.print_colored(usage, COLOR_RED);
                return CmdResult::Ok;
            }
            _ => operands.push(arg),
        }
    }
    if operands.len() < 2 {
        console.print_colored(usage, COLOR_RED);
        return CmdResult::Ok;
    }
    let dest = operands.pop().unwrap();
    let error_prefix = if moving { "Error moving: " } else { "Error copying: " };
    let result = transfer_paths(&operands, dest, options, |src, dst, result| match result {
        Ok(bytes) => {
            console.print_colored(if moving { "Moved: " } else { "Copied: " }, COLOR_GREEN);
            console.print(&format!("{src} -> {dst}"));
            if !moving {
                console.print(&format!(" ({bytes} bytes)"));
            }
            console.put_char('\n');
        }
        Err(error) => {
            console.print_colored(error_prefix, COLOR_RED);
            console.print(&format!("{error}: {src} -> {dst}\n"));
        }
    });
    if let Err(error) = result {
        console.print_colored(error_prefix, COLOR_RED);
        console.print(&format!("{error}: {dest}\n"));
    }
    CmdResult::Ok
}
