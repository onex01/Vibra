use super::CmdResult;
use crate::framebuffer::Console;
use crate::fs::{self, settings::Settings, FsError};
use crate::net::{self, dns, profile::Profile};
use alloc::format;

pub fn install(args: &[&str], console: &mut Console) -> CmdResult {
    let [src, dst] = args else {
        console.print("Usage: install <ro source mount> <rw FAT32 target mount>\n");
        return CmdResult::Ok;
    };
    let result = Settings::current(dns::server()).and_then(|s| fs::install::install(src, dst, &s));
    match result {
        Ok(id) => console.print(&format!("UEFI installation verified on {dst} ({id:08X})\n")),
        Err(e) => console.print(&format!(
            "install failed: {e}. Check the target for partial files.\n"
        )),
    }
    CmdResult::Ok
}

pub fn config(args: &[&str], console: &mut Console) -> CmdResult {
    let current = || Settings::current(dns::server());
    let result = (|| -> Result<(), FsError> {
        match args {
            [] | ["show"] => {
                let s = current()?;
                console.print(&format!("hostname={} dns={} network={}\n", s.hostname, s.dns, s.network));
                console.print("Configuration files /etc/hostname and /etc/network.conf\n");
                if net::is_initialized() {
                    console.print(&format!("Active IPv4={} DNS={}\n", core::net::Ipv4Addr::from(net::get_local_ip()), dns::server()));
                } else { console.print("Active network unavailable\n"); }
            }
            ["check"] => {
                current()?;
                console.print("Configuration valid\n");
            }
            ["mounts"] => {
                let count = fs::system_config::apply_mounts()?;
                console.print(&format!("Applied {count} mount entries\n"));
            }
            ["users"] => {
                let count = fs::system_config::apply_users()?;
                console.print(&format!("Applied {count} account metadata entries\n"));
            }
            ["network", rest @ ..] => {
                let mut settings = current()?;
                settings.network = Profile::parse(rest).ok_or(FsError::InvalidPath)?;
                settings.apply()?;
                console.print(&format!("Selected network {} in RAM. Use config apply or save for boot.\n", settings.network));
            }
            ["apply"] => {
                let settings = current()?;
                settings.activate();
                if !net::is_initialized() {
                    console.print("Network unavailable\n");
                } else {
                    match net::apply_profile(settings.network) {
                        Ok(()) => console.print(&format!("Network active {}\n", core::net::Ipv4Addr::from(net::get_local_ip()))),
                        Err(e) => console.print(&format!("Network setup failed {e:?}\n")),
                    }
                }
            }
            ["dns", ip] => {
                let server = ip.parse().map_err(|_| FsError::InvalidPath)?;
                let mut settings = current()?;
                Settings::new(&settings.hostname, server)?;
                settings.dns = server;
                settings.apply()?;
                console.print(&format!("DNS server set to {server}\n"));
            }
            ["save", dst] => {
                current()?.save(dst)?;
                console.print("Settings saved and verified\n");
            }
            ["reload", src] => {
                fs::settings::reload(src)?.apply()?;
                console.print("Settings loaded\n");
            }
            ["reset"] => {
                Settings::new("vibra", [10, 0, 2, 3].into())?.apply()?;
                console.print("Settings reset in RAM\n");
            }
            _ => {
                console.print("Usage: config [show|check|dns <IPv4>|apply|mounts|users|save <mount>|reload <mount>|reset]\n       config network default|dhcp|static <IPv4/prefix> <gateway>\n       edit /etc/network.conf, then config check and config apply\n")
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        console.print(&format!("config failed: {e}\n"));
    }
    CmdResult::Ok
}
