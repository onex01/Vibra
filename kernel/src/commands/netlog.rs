use super::CmdResult;
use crate::{framebuffer::Console, net::netlog};

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    match args {
        ["apply"] => match crate::fs::service_config::read_netlog() {
            Ok(config) => apply_config(&config, console),
            Err(error) => console.print(&alloc::format!("Network log configuration failed {error}\n")),
        },
        ["on", ip] | ["on", ip, _] => {
            let endpoint = ip.parse::<core::net::Ipv4Addr>().ok().zip(
                args.get(2).map_or(Some(5514), |s| s.parse::<u16>().ok()));
            match endpoint {
                Some((ip, port)) => match netlog::start(ip.octets(), port) {
                    Ok(()) => console.print("Network log enabled, retained boot and shell logs will be sent in plaintext\n"),
                    Err(error) => console.print(&alloc::format!("Network log refused {error:?}\n")),
                },
                None => console.print("Invalid IPv4 address or UDP port\n"),
            }
        }
        ["off"] => { netlog::stop(); console.print("Network log disabled\n"); }
        ["flush"] => {
            let targets = (crate::boot_log::total_len(), crate::boot_log::session_total());
            let mut deadline = crate::timer::deadline_ms(30_000);
            loop {
                let Some(status) = netlog::status() else {
                    console.print("Network log disabled\n"); break;
                };
                if status.boot_cursor >= targets.0 && status.shell_cursor >= targets.1 {
                    console.print("Network log submitted through current cursors, UDP receipt is unconfirmed\n"); break;
                }
                if crate::poll_cancel() { console.print("Network log flush cancelled\n"); break; }
                if deadline.expired() { console.print("Network log flush timed out, background retry remains enabled\n"); break; }
                crate::net::poll_recv_once();
                netlog::poll();
                core::hint::spin_loop();
            }
        }
        [] | ["status"] => {
            if let Some(s) = netlog::status() {
                console.print(&alloc::format!("Network log enabled destination={} port={} run={:016x}\nboot={} shell={} packets={} bytes={} overwritten={} send_failures={}\nUDP delivery is unconfirmed, transport is plaintext\n",
                    core::net::Ipv4Addr::from(s.destination), s.port, s.run, s.boot_cursor, s.shell_cursor,
                    s.packets, s.bytes, s.overwritten, s.failures));
            } else { console.print("Network log disabled\n"); }
        }
        _ => console.print("Usage netlog apply | on <IPv4> [UDP-port] | off | status | flush\n"),
    }
    CmdResult::Ok
}

/// Validation and a failed replacement preserve the existing collector where possible.
fn apply_config(config: &crate::fs::service_config::NetlogConfig, console: &mut Console) {
    if !config.enabled {
        netlog::stop();
        console.print("Network log disabled by configuration\n");
        return;
    }
    let previous = netlog::status();
    if previous.is_some_and(|old| old.destination == config.destination.octets() && old.port == config.port) {
        console.print("Network log already uses the configured collector\n");
        return;
    }
    // start validates the endpoint and network before checking AlreadyRunning.
    // Keep the current service until those checks have passed.
    let result = match netlog::start(config.destination.octets(), config.port) {
        Err(netlog::Error::AlreadyRunning) => {
            netlog::stop();
            netlog::start(config.destination.octets(), config.port)
        }
        result => result,
    };
    match result {
        Ok(()) => console.print("Network log configured, retained logs will be sent in plaintext\n"),
        Err(error) => {
            console.print(&alloc::format!("Network log refused {error:?}\n"));
            if netlog::status().is_none() {
                if let Some(old) = previous {
                    match netlog::start(old.destination, old.port) {
                        Ok(()) => console.print("Previous collector restored with a new log run\n"),
                        Err(restore) => console.print(&alloc::format!("Previous collector could not be restored {restore:?}\n")),
                    }
                }
            }
        }
    }
}
