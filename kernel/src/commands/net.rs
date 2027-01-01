// Команды сети: ping, ifconfig

use super::CmdResult;
use crate::net::dns::{self, Type};
use core::net::{IpAddr, Ipv4Addr};
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_YELLOW};

/// Serve diagnostic exec requests until local cancellation.
pub fn sshd(args: &[&str], console: &mut Console) -> CmdResult {
    let configured = if args.is_empty() {
        match crate::fs::service_config::read_sshd() {
            Ok(config) => Some(config),
            Err(error) => {
                console.print(&alloc::format!("SSH configuration failed {error}\n"));
                return CmdResult::Ok;
            }
        }
    } else { None };
    let params = if let Some(config) = configured.as_ref() {
        Some((config.host_seed.as_str(), config.authorized_keys.as_str(), config.port))
    } else {
        match args {
            [seed, authorized] => Some((*seed, *authorized, 22)),
            [seed, authorized, port] => port.parse::<u16>().ok()
                .filter(|port| *port != 0).map(|port| (*seed, *authorized, port)),
            _ => None,
        }
    };
    let Some((seed, authorized, port)) = params else {
        console.print("Usage sshd [<host-seed32-file> <authorized.pub> [port]]\n");
        return CmdResult::Ok;
    };
    if let Err(error) = crate::net::ssh::run(seed, authorized, port, |text| console.print(text)) {
        console.print(&alloc::format!("SSH refused {error:?}\n"));
    }
    CmdResult::Ok
}

/// ping <ip> — ICMP ping
pub fn ping(args: &[&str], console: &mut Console) -> CmdResult {
    if !crate::net::is_initialized() {
        console.print_colored("[NET] Сеть не инициализирована\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    if args.is_empty() {
        console.print_colored("Использование: ping <ipv4|host> [count]\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    let target_ip = match args[0].parse::<Ipv4Addr>() {
        Ok(ip) => ip.octets(),
        Err(_) if args[0].bytes().all(|c| c.is_ascii_digit() || c == b'.') => {
            console.print("Invalid IPv4 address\n");
            return CmdResult::Ok;
        }
        Err(_) => match dns::resolve(args[0], Type::A, dns::server(), 53) {
            Ok(records) => match records.first() {
                Some(IpAddr::V4(ip)) => ip.octets(),
                _ => return CmdResult::Ok,
            },
            Err(e) => {
                console.print(&alloc::format!("DNS error {e:?}\n"));
                return CmdResult::Ok;
            }
        },
    };
    let count = match args {
        [_] => Some(4),
        [_, n] => n.parse::<u16>().ok().filter(|n| *n != 0),
        _ => None,
    };
    let Some(count) = count else {
        console.print("Usage: ping <ipv4|host> [count 1..65535]\n");
        return CmdResult::Ok;
    };
    let mut received = 0u64;
    let (mut min, mut total, mut max) = (u64::MAX, 0u64, 0u64);
    for seq in 0..count {
        if crate::poll_cancel() { return CmdResult::Ok; }
        if let Some(ms) = crate::net::icmp::probe(target_ip, seq) {
            received += 1;
            min = min.min(ms);
            total = total.saturating_add(ms);
            max = max.max(ms);
            console.print(&alloc::format!("Reply from {} seq={seq} time={ms}ms\n", Ipv4Addr::from(target_ip)));
        } else if crate::is_cancelled() {
            return CmdResult::Ok;
        } else {
            console.print(&alloc::format!("No reply seq={seq}\n"));
        }
        if seq + 1 < count { crate::timer::sleep_ms(100); }
    }
    console.print(&alloc::format!("PING sent={count} received={received} lost={}\n", u64::from(count) - received));
    if received != 0 {
        console.print(&alloc::format!("RTT min/avg/max = {min}/{}/{max} ms\n", total / received));
    }
    CmdResult::Ok
}

/// ifconfig — показать информацию о сети
pub fn ifconfig(args: &[&str], console: &mut Console) -> CmdResult {
    if args == ["up"] {
        if crate::net::is_initialized() {
            console.print("Interface already initialized\n");
            return CmdResult::Ok;
        }
        match crate::drivers::e1000::start_pcie() {
            Ok(mac) => {
                crate::net::init_interface(mac, false);
                console.print("Intel PCIe enabled, use dhcp or select a static profile\n");
            }
            Err(e) => console.print(&alloc::format!("Intel PCIe refused: {e}\n")),
        }
        return CmdResult::Ok;
    } else if !args.is_empty() {
        console.print("Usage: ifconfig [up]\n");
        return CmdResult::Ok;
    }
    if !crate::net::is_initialized() {
        console.print_colored("[NET] Сеть не инициализирована\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    let mac = crate::net::get_local_mac();
    let ip = crate::net::get_local_ip();
    let gw = crate::net::get_gateway();
    let mask = crate::net::get_subnet_mask();

    let link = if crate::drivers::e1000::get_mac().is_some() {
        crate::drivers::e1000::link().unwrap_or("unknown")
    } else if crate::drivers::rtl8139::get_mac().is_some() {
        "unknown"
    } else {
        crate::drivers::virtio_net::link().unwrap_or("unknown")
    };
    console.print(&alloc::format!("eth0: link={link}\n"));
    console.print_colored("  MAC: ", COLOR_CYAN);
    console.print(&alloc::format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\n",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]));
    console.print_colored("  IP: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", ip[0], ip[1], ip[2], ip[3]));
    console.print_colored("  Шлюз: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", gw[0], gw[1], gw[2], gw[3]));
    console.print_colored("  Маска: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", mask[0], mask[1], mask[2], mask[3]));
    console.print(&alloc::format!("  DNS: {}\n", dns::server()));


    if let Some(seconds) = crate::net::lease_remaining() {
        console.print(&alloc::format!("  DHCP lease remaining {seconds}s\n"));
    }
    // Показываем ARP таблицу
    let arp_table = crate::net::get_arp_table();
    if !arp_table.is_empty() {
        console.print_colored("\nARP таблица:\n", COLOR_CYAN);
        for entry in arp_table.iter() {
            console.print(&alloc::format!("  {}.{}.{}.{} -> {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\n",
                entry.ip[0], entry.ip[1], entry.ip[2], entry.ip[3],
                entry.mac[0], entry.mac[1], entry.mac[2],
                entry.mac[3], entry.mac[4], entry.mac[5]));
        }
    }

    CmdResult::Ok
}

/// Show recognized Intel Wireless 7260/7265/8260 hardware and readiness.
pub fn wifi(args: &[&str], console: &mut Console) -> CmdResult {
    if args == ["diag"] {
        for line in crate::drivers::iwlwifi::diagnostics() {
            console.print(&line);
            console.print("\n");
        }
        return CmdResult::Ok;
    }
    if let ["firmware", path] = args {
        match crate::drivers::iwlwifi::firmware_check(path) {
            Ok(summary) => {
                console.print(&alloc::format!("{summary}\n"));
                console.print("Container inspected. Firmware has not been loaded into the adapter.\n");
            }
            Err(error) => console.print(&alloc::format!("Firmware check failed {error}\n")),
        }
        return CmdResult::Ok;
    }
    if !args.is_empty() && args != ["status"] {
        console.print_colored("Usage: wifi [status|diag|firmware <path>]\n", COLOR_YELLOW);
        console.print("Wi-Fi association is not implemented yet.\n");
        return CmdResult::Ok;
    }

    let adapters = crate::drivers::iwlwifi::supported_adapters();
    if adapters.is_empty() {
        console.print("No supported Intel 7260/7265/8260 adapter detected.\n");
        return CmdResult::Ok;
    }

    for adapter in adapters {
        console.print(&alloc::format!(
            "Intel {:?} [{:04X}:{:04X}] at {:02X}:{:02X}.{}; firmware {}; data path unavailable\n",
            adapter.family,
            adapter.pci.vendor_id,
            adapter.pci.device_id,
            adapter.pci.bus,
            adapter.pci.dev,
            adapter.pci.func,
            adapter.firmware_requirement,
        ));
    }
    CmdResult::Ok
}

/// Send one datagram and check the peer's echo without printing untrusted data.
pub fn udpecho(args: &[&str], console: &mut Console) -> CmdResult {
    let endpoint = match args {
        [ip, port, _] => ip.parse::<core::net::Ipv4Addr>().ok().zip(port.parse::<u16>().ok()),
        _ => None,
    };
    let Some((ip, port)) = endpoint.filter(|(_, port)| *port != 0) else {
        console.print("Usage: udpecho <ipv4> <port> <text>\n");
        return CmdResult::Ok;
    };
    if !crate::net::is_initialized() {
        console.print("UDP network unavailable\n");
        return CmdResult::Ok;
    }
    let Ok(socket) = crate::net::udp::Socket::bind(49152) else {
        console.print("UDP bind failed\n");
        return CmdResult::Ok;
    };
    let bytes = args[2].as_bytes();
    if let Err(e) = socket.send_to(ip.octets(), port, bytes) {
        console.print(&alloc::format!("UDP send failed {e:?}\n"));
        return CmdResult::Ok;
    }
    let mut deadline = crate::timer::deadline_ms(3000);
    while !deadline.expired() {
        if crate::poll_cancel() { return CmdResult::Ok; }
        crate::net::poll_recv();
        if let Some(reply) = socket.recv() {
            if reply.source == ip.octets() && reply.port == port && reply.payload == bytes {
                console.print(&alloc::format!("UDP echo OK {} bytes\n", bytes.len()));
                return CmdResult::Ok;
            }
        }
    }
    console.print("UDP echo timeout\n");
    CmdResult::Ok
}

pub fn nslookup(args: &[&str], console: &mut Console) -> CmdResult {
    let (ty, args) = match args {
        ["-6", rest @ ..] => (Type::Aaaa, rest),
        _ => (Type::A, args),
    };
    let endpoint = match args {
        [_] => Some((dns::server(), 53)),
        [_, ip] => ip.parse().ok().map(|ip| (ip, 53)),
        [_, ip, port] => ip.parse().ok().zip(port.parse().ok()),
        _ => None,
    };
    let Some((server, port)) = endpoint.filter(|(_, port)| *port != 0) else {
        console.print("Usage: nslookup [-6] <host> [server-ipv4 [port]]\n");
        return CmdResult::Ok;
    };
    if !crate::net::is_initialized() {
        console.print("DNS network unavailable\n");
        return CmdResult::Ok;
    }
    match dns::resolve(args[0], ty, server, port) {
        Ok(records) => for addr in records {
            console.print(&alloc::format!("DNS {} = {addr}\n", args[0]));
        },
        Err(e) => console.print(&alloc::format!("DNS error {e:?}\n")),
    }
    CmdResult::Ok
}

pub fn wget(args: &[&str], console: &mut Console) -> CmdResult {
    use crate::fs::{self, FsError};
    let [url, path] = args else {
        console.print("Usage: wget http://host[:port]/path <new-file>\n");
        return CmdResult::Ok;
    };
    if !crate::net::is_initialized() {
        console.print("HTTP network unavailable\n");
        return CmdResult::Ok;
    }
    let result = fs::download(path, |write| {
        let mut disk_error = None;
        crate::net::http::get(url, |data| {
            disk_error = write(data).err();
            disk_error.is_none()
        }).map_err(|error| {
            console.print(&alloc::format!("HTTP error {error:?}\n"));
            disk_error.unwrap_or(if crate::is_cancelled() { FsError::Cancelled } else { FsError::IoError })
        })
    });
    match result {
        Ok(n) => console.print(&alloc::format!("HTTP saved {n} bytes\n")),
        Err(e) => console.print(&alloc::format!("wget failed: {e}\n")),
    }
    CmdResult::Ok
}

pub fn dhcp(args: &[&str], console: &mut Console) -> CmdResult {
    if !crate::net::is_initialized() {
        console.print("DHCP network unavailable\n");
        return CmdResult::Ok;
    }
    if !matches!(args, [] | ["renew"]) {
        console.print("Usage: dhcp [renew]\n");
        return CmdResult::Ok;
    }
    let renew = !args.is_empty();
    match crate::net::configure_dhcp(renew) {
        Ok(l) => console.print(&alloc::format!("DHCP {} {} for {}s via {} DNS {}\n",
            if renew { "renewed" } else { "bound" }, Ipv4Addr::from(l.ip), l.seconds,
            Ipv4Addr::from(l.router), Ipv4Addr::from(l.dns))),
        Err(e) => console.print(&alloc::format!("DHCP failed {e:?}\n")),
    }
    CmdResult::Ok
}

/// Passive PCI and queue snapshot. No reset, MMIO enable or frame transmission.
pub fn diagnostic(console: &mut Console) {
    use crate::drivers::{e1000, intel_lan, pci};
    let devices = pci::find_all_devices_by_class(2, 0);
    if devices.is_empty() { console.print("No PCI Ethernet controller\n"); }
    for d in devices {
        console.print(&alloc::format!("Ethernet {:02x}:{:02x}.{} {:04x}:{:04x}\n",
            d.bus, d.dev, d.func, d.vendor_id, d.device_id));
        if d.vendor_id == 0x8086 && intel_lan::name(d.device_id).is_some() {
            console.print(&e1000::diagnostic(d));
            if !crate::net::is_initialized() && d.device_id != intel_lan::LEGACY {
                console.print("  Experimental PCIe handoff via ifconfig up\n");
            }
        }
    }
    console.print(&crate::drivers::virtio_net::diagnostic());
    let (rx, _, tx, _) = crate::net::stats();
    console.print(&alloc::format!("IPv4={} RX={rx} TX={tx}\n", Ipv4Addr::from(crate::net::get_local_ip())));
}
