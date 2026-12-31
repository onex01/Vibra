// Команды сети: ping, ifconfig

use super::CmdResult;
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_GREEN, COLOR_YELLOW};

/// ping <ip> — ICMP ping
pub fn ping(args: &[&str], console: &mut Console) -> CmdResult {
    if !crate::net::is_initialized() {
        console.print_colored("[NET] Сеть не инициализирована\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    if args.is_empty() {
        console.print_colored("Использование: ping <ip-адрес>\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    let target_ip = crate::net::ip::parse_ip(args[0]);
    let count = if args.len() > 1 {
        args[1].parse().unwrap_or(4)
    } else {
        4
    };

    // Выполняем ping через println! для вывода
    crate::net::icmp::ping(target_ip, count);
    CmdResult::Ok
}

/// ifconfig — показать информацию о сети
pub fn ifconfig(_args: &[&str], console: &mut Console) -> CmdResult {
    if !crate::net::is_initialized() {
        console.print_colored("[NET] Сеть не инициализирована\n", COLOR_YELLOW);
        return CmdResult::Ok;
    }

    let mac = crate::net::get_local_mac();
    let ip = crate::net::get_local_ip();
    let gw = crate::net::get_gateway();
    let mask = crate::net::get_subnet_mask();

    console.print_colored("eth0: flags=4163<UP,BROADCAST,RUNNING,MULTICAST>\n", COLOR_GREEN);
    console.print_colored("  MAC: ", COLOR_CYAN);
    console.print(&alloc::format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\n",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]));
    console.print_colored("  IP: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", ip[0], ip[1], ip[2], ip[3]));
    console.print_colored("  Шлюз: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", gw[0], gw[1], gw[2], gw[3]));
    console.print_colored("  Маска: ", COLOR_CYAN);
    console.print(&alloc::format!("{}.{}.{}.{}\n", mask[0], mask[1], mask[2], mask[3]));
    console.print_colored("  Статус: ", COLOR_CYAN);
    console.print_colored("активен\n", COLOR_GREEN);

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
    if !args.is_empty() && args != ["status"] {
        console.print_colored("Usage: wifi status\n", COLOR_YELLOW);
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
