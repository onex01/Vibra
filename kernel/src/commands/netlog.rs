use super::CmdResult;
use crate::{framebuffer::Console, net::netlog};

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    match args {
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
        _ => console.print("Usage netlog on <IPv4> [UDP-port] | off | status | flush\n"),
    }
    CmdResult::Ok
}
