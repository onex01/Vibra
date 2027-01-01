pub mod help;
pub mod version;
pub mod ls;
pub mod touch;
pub mod cd;
pub mod cp;
pub mod mv;
mod transfer;
pub mod mkdir;
pub mod rmdir;
pub mod cat;
pub mod rm;
pub mod edit;
pub mod echo;
pub mod clear;
pub mod pwd;
pub mod uptime;
pub mod quit;
pub mod diag;
mod field;
pub mod diag_hw;
pub mod diag_usb;
pub mod log;
pub mod neofetch;
pub mod mount;
pub mod df;
pub mod uname;
pub mod reboot;
pub mod tree;
pub mod top;
pub mod whoami;
pub mod su;
pub mod id;
pub mod free;
pub mod ps;
pub mod hostname;
pub mod install;
pub mod date;
pub mod lspci;
pub mod beep;
pub mod kill;
pub mod run;
pub mod history;
pub mod net;
pub mod netlog;
pub mod vktst;
pub mod umount;
pub mod sync;
pub mod disks;

use alloc::vec::Vec;
use spin::Mutex;

use crate::framebuffer::Console;

/// Результат выполнения команды
#[derive(Clone, Copy)]
pub enum CmdResult {
    Ok,
    Continue, // для команд типа clear, которые меняют состояние консоли
    Exit,
}

pub type CmdFn = fn(&[&str], &mut Console) -> CmdResult;

#[derive(Clone, Copy)]
pub struct Command {
    pub name: &'static str,
    pub help: &'static str,
    pub func: CmdFn,
}

pub const COMMANDS: &[Command] = &[
    Command { name: "netlog", help: "export retained logs over UDP", func: netlog::run },
    Command { name: "vktst",   help: "Vibra Kernel Tests (interactive)", func: vktst::run },
    Command { name: "help",    help: "show this help",             func: help::run },
    Command { name: "version", help: "show OS/kernel version",     func: version::run },
    Command { name: "clear",   help: "clear screen",               func: clear::run },
    Command { name: "ls",      help: "list files and directories", func: ls::run },
    Command { name: "pwd",     help: "print working directory",    func: pwd::run },
    Command { name: "touch",   help: "create empty file",          func: touch::run },
    Command { name: "cd",      help: "change directory",           func: cd::run },
    Command { name: "cp",      help: "cp [-r] [--] <source>... <destination>", func: cp::run },
    Command { name: "mv",      help: "mv [--] <source>... <destination>", func: mv::run },
    Command { name: "mkdir",   help: "create directory",           func: mkdir::run },
    Command { name: "rmdir",   help: "remove empty directory",      func: rmdir::run },
    Command { name: "cat",     help: "print file contents",        func: cat::run },
    Command { name: "edit",    help: "edit/create file contents",  func: edit::run },
    Command { name: "echo",    help: "print text to screen",       func: echo::run },
    Command { name: "rm",      help: "remove file or directory",   func: rm::run },
    Command { name: "fsck",    help: "inspect FAT32 allocation without repairs", func: df::fsck },
    Command { name: "df",      help: "show disk/filesystem usage", func: df::run },
    Command { name: "uptime",  help: "show system uptime",         func: uptime::run },
    Command { name: "neofetch", help: "system info (logo + info)",  func: neofetch::run },
    Command { name: "mount",   help: "mount filesystems",          func: mount::run },
    Command { name: "umount",  help: "unmount a filesystem",       func: umount::run },
    Command { name: "sync",    help: "flush filesystem metadata",  func: sync::run },
    Command { name: "disks",   help: "list block devices/partitions", func: disks::run },
    Command { name: "uname",    help: "system information",        func: uname::run },
    Command { name: "diag",     help: "run kernel diagnostics",    func: diag::run },
    Command { name: "log",      help: "show boot log (log [lines])", func: log::run },
    Command { name: "reboot",   help: "reboot the system",        func: reboot::run },
    Command { name: "tree",     help: "show directory tree",      func: tree::run },
    Command { name: "top",      help: "system monitor (htop-like)", func: top::run },
    Command { name: "whoami",   help: "show current user",         func: whoami::run },
    Command { name: "id",       help: "show user/group ids",       func: id::run },
    Command { name: "su",       help: "switch user",               func: su::run },
    Command { name: "free",     help: "show memory usage",         func: free::run },
    Command { name: "ps",       help: "show running processes",    func: ps::run },
    Command { name: "install", help: "install UEFI files from RO media to a FAT32 rw mount", func: install::install },
    Command { name: "config", help: "check, apply and persist /etc configuration", func: install::config },
    Command { name: "hostname", help: "show/set system hostname",  func: hostname::run },
    Command { name: "date",     help: "show current time",        func: date::run },
    Command { name: "lspci",   help: "list PCI devices",          func: lspci::run },
    Command { name: "quit",    help: "halt the system",            func: quit::run },
    Command { name: "history", help: "show command history",       func: history::run },
    Command { name: "ping",    help: "ICMP ping to IPv4 or host",    func: net::ping },
    Command { name: "dhcp", help: "acquire or renew an IPv4 lease", func: net::dhcp },
    Command { name: "wget", help: "download HTTP into a new file", func: net::wget },
    Command { name: "nslookup", help: "DNS lookup over UDP (A or AAAA)", func: net::nslookup },
    Command { name: "udpecho", help: "Verify a UDP echo reply", func: net::udpecho },
    Command { name: "ifconfig", help: "show Ethernet, up enables Intel PCIe",    func: net::ifconfig },
    Command { name: "wifi",    help: "show supported Wi-Fi adapter status", func: net::wifi },
    Command { name: "sshd", help: "serve SSH using /etc/sshd.conf or explicit key paths", func: net::sshd },
    Command { name: "run",     help: "run Vibra Script (.vs) file or -e code", func: run::run },
    Command { name: "beep",    help: "PC speaker: beep <hz> [ms]",  func: beep::run },
    Command { name: "kill",    help: "terminate process by PID",    func: kill::run },
];

// Built-ins are the immutable first part of the registry. Fail the build if
// two entries would publish the same name with different lookup precedence.
const _: () = {
    let mut i = 0;
    while i < COMMANDS.len() {
        let mut j = i + 1;
        while j < COMMANDS.len() {
            assert!(
                !same_name(COMMANDS[i].name, COMMANDS[j].name),
                "duplicate built-in shell command name"
            );
            j += 1;
        }
        i += 1;
    }
};

const fn same_name(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// Only register_command may mutate this list.
static EXTRA_COMMANDS: Mutex<Vec<Command>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistrationResult {
    Registered,
    DuplicateBuiltin,
    DuplicateExtra,
}

/// Add an external command by its exact, case-sensitive name.
/// On collision the existing handler and help remain unchanged. Legacy
/// callers that use registration as a statement may ignore the outcome.
pub fn register_command(cmd: Command) -> RegistrationResult {
    if find_builtin(cmd.name).is_some() {
        return RegistrationResult::DuplicateBuiltin;
    }

    let mut extra = EXTRA_COMMANDS.lock();
    if extra.iter().any(|existing| existing.name == cmd.name) {
        return RegistrationResult::DuplicateExtra;
    }
    extra.push(cmd);
    RegistrationResult::Registered
}

fn find_builtin(name: &str) -> Option<Command> {
    COMMANDS.iter().find(|cmd| cmd.name == name).copied()
}

pub fn find_command(name: &str) -> Option<Command> {
    find_builtin(name).or_else(|| {
        let extra = EXTRA_COMMANDS.lock();
        extra.iter().find(|cmd| cmd.name == name).copied()
    })
}

/// Enumerate the registry in display order without holding the lock while
/// the consumer iterates (help can print to the console).
fn all_commands() -> impl Iterator<Item = Command> {
    let extra = EXTRA_COMMANDS.lock().clone();
    COMMANDS.iter().copied().chain(extra)
}

/// Для tab-completion: список всех имен команд
pub fn command_names() -> Vec<&'static str> {
    all_commands().map(|cmd| cmd.name).collect()
}
