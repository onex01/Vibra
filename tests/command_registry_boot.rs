//! Test-only entry point, built by command_registry_qemu.py.
#![no_std]
#![no_main]

use vibra_kernel as kernel;
use kernel::commands::{self, CmdResult, Command, RegistrationResult};
use kernel::framebuffer::Console;

fn original(_: &[&str], console: &mut Console) -> CmdResult {
    console.print("REGISTRY original handler\n");
    CmdResult::Ok
}

fn rejected(_: &[&str], _: &mut Console) -> CmdResult {
    panic!("rejected handler was dispatched");
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let bc = kernel::init();
    let cmd = Command {
        name: "zzprobe",
        help: "registry probe help",
        func: original,
    };
    assert_eq!(commands::register_command(cmd), RegistrationResult::Registered);
    assert_eq!(commands::register_command(cmd), RegistrationResult::DuplicateExtra);
    let collision = Command { help: "rejected help", func: rejected, ..cmd };
    assert_eq!(commands::register_command(collision), RegistrationResult::DuplicateExtra);
    assert_eq!(
        commands::register_command(Command { name: "echo", ..collision }),
        RegistrationResult::DuplicateBuiltin,
    );
    // Same handler is useful under a distinct name; legacy callers may
    // keep registering commands as statements without reading the result.
    commands::register_command(Command { name: "zzalias", ..cmd });

    let names = commands::command_names();
    assert!(names.iter().enumerate().all(|(i, name)| !names[..i].contains(name)));
    assert!(names.ends_with(&["zzprobe", "zzalias"]));
    assert!(commands::find_command("zzalias").is_some());
    assert!(commands::find_command("ZZPROBE").is_none());
    kernel::shell_loop(bc);
}
