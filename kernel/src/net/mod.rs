// Polling Ethernet/IPv4 stack for e1000, RTL8139 and virtio-net.

pub mod arp;
pub mod dhcp;
pub mod profile;
pub mod ip;
pub mod udp;
pub mod dns;
pub mod tcp;
pub mod tcp_server;
pub mod ssh;
pub mod netlog;
pub mod http;
pub mod icmp;

use crate::println;
use spin::Mutex;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Счётчики для `top`: пакеты и байты на уровне Ethernet.
static RX_PACKETS: AtomicU64 = AtomicU64::new(0);
static RX_BYTES: AtomicU64 = AtomicU64::new(0);
static TX_PACKETS: AtomicU64 = AtomicU64::new(0);
static TX_BYTES: AtomicU64 = AtomicU64::new(0);

/// (rx_packets, rx_bytes, tx_packets, tx_bytes).
pub fn stats() -> (u64, u64, u64, u64) {
    (
        RX_PACKETS.load(Ordering::Relaxed),
        RX_BYTES.load(Ordering::Relaxed),
        TX_PACKETS.load(Ordering::Relaxed),
        TX_BYTES.load(Ordering::Relaxed),
    )
}

/// Сетевой интерфейс
pub struct NetInterface {
    mac: [u8; 6],
    ip: [u8; 4],
    gateway: [u8; 4],
    subnet_mask: [u8; 4],
    lease: Option<(dhcp::Lease, u64)>,
}

static NET_INTERFACE: Mutex<Option<NetInterface>> = Mutex::new(None);
static NET_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Инициализация сети
pub fn init(mac: [u8; 6]) {
    init_interface(mac, true);
}

pub fn init_interface(mac: [u8; 6], qemu: bool) {
    // IP адрес QEMU user-mode networking: 10.0.2.15
    // Шлюз (DHCP server): 10.0.2.2
    let ip = if qemu { [10, 0, 2, 15] } else { [0; 4] };
    let gateway = if qemu { [10, 0, 2, 2] } else { [0; 4] };
    let subnet_mask = if qemu { [255, 255, 255, 0] } else { [0; 4] };

    println!("[NET] Initializing network interface...");
    println!("[NET] MAC: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    println!("[NET] IP: {}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
    println!("[NET] Gateway: {}.{}.{}.{}", gateway[0], gateway[1], gateway[2], gateway[3]);
    println!("[NET] Netmask: {}.{}.{}.{}", subnet_mask[0], subnet_mask[1], subnet_mask[2], subnet_mask[3]);

    *NET_INTERFACE.lock() = Some(NetInterface {
        mac,
        ip,
        gateway,
        subnet_mask,
        lease: None,
    });
    NET_INITIALIZED.store(true, Ordering::SeqCst);
    println!("[NET] Network interface initialized");
}

/// Получить MAC адрес локального интерфейса
pub fn get_local_mac() -> [u8; 6] {
    match NET_INTERFACE.lock().as_ref() {
        Some(iface) => iface.mac,
        None => [0; 6],
    }
}

impl NetInterface {
    fn invalidate_lease(&mut self) {
        self.ip = [0; 4];
        self.gateway = [0; 4];
        self.subnet_mask = [0; 4];
        self.lease = None;
    }
}

fn current_lease() -> Option<(dhcp::Lease, u64)> {
    let now = crate::timer::uptime_ms();
    let mut guard = NET_INTERFACE.lock();
    let iface = guard.as_mut()?;
    let (lease, end) = iface.lease?;
    if now >= end {
        iface.invalidate_lease();
        return None;
    }
    Some((lease, (end - now).div_ceil(1000)))
}

pub fn lease_remaining() -> Option<u64> {
    current_lease().map(|(_, remaining)| remaining)
}

pub fn configure_dhcp(renew: bool) -> Result<dhcp::Lease, dhcp::Error> {
    let previous = if renew { Some(current_lease().ok_or(dhcp::Error::NoLease)?.0) } else { None };
    let response = dhcp::request(previous);
    let now = crate::timer::uptime_ms();
    let mut guard = NET_INTERFACE.lock();
    let iface = guard.as_mut().ok_or(dhcp::Error::Send)?;
    if renew && response == Err(dhcp::Error::Rejected) {
        iface.invalidate_lease();
    }
    let lease = response?;
    iface.ip = lease.ip;
    iface.gateway = lease.router;
    iface.subnet_mask = lease.mask;
    iface.lease = Some((lease, now.saturating_add(u64::from(lease.seconds) * 1000)));
    drop(guard);
    arp::ARP_TABLE.lock().clear();
    *dns::SERVER.lock() = lease.dns.into();
    Ok(lease)
}

/// Apply a selected profile outside the settings disk operation. Starting
/// DHCP must not leave the default QEMU address active on a different LAN.
pub fn apply_profile(profile: profile::Profile) -> Result<(), dhcp::Error> {
    use profile::Profile;
    let (ip, mask, router) = match profile {
        Profile::Default if crate::drivers::e1000::manual_port() => ([0; 4], [0; 4], [0; 4]),
        Profile::Default => ([10, 0, 2, 15], [255, 255, 255, 0], [10, 0, 2, 2]),
        Profile::Static(config) => config.parts(),
        Profile::Dhcp => ([0; 4], [0; 4], [0; 4]),
    };
    {
        let mut guard = NET_INTERFACE.lock();
        let iface = guard.as_mut().ok_or(dhcp::Error::Send)?;
        iface.ip = ip;
        iface.gateway = router;
        iface.subnet_mask = mask;
        iface.lease = None;
    }
    arp::ARP_TABLE.lock().clear();
    if profile == Profile::Dhcp { configure_dhcp(false)?; }
    Ok(())
}

/// Получить IP адрес локального интерфейса
pub fn get_local_ip() -> [u8; 4] {
    current_lease();
    match NET_INTERFACE.lock().as_ref() {
        Some(iface) => iface.ip,
        None => [0; 4],
    }
}

/// Получить адрес шлюза
pub fn get_gateway() -> [u8; 4] {
    match NET_INTERFACE.lock().as_ref() {
        Some(iface) => iface.gateway,
        None => [0; 4],
    }
}

/// Получить маску подсети
pub fn get_subnet_mask() -> [u8; 4] {
    match NET_INTERFACE.lock().as_ref() {
        Some(iface) => iface.subnet_mask,
        None => [0; 4],
    }
}

/// Проверить, инициализирована ли сеть
pub fn is_initialized() -> bool {
    NET_INITIALIZED.load(Ordering::SeqCst)
}

/// Отправить Ethernet кадр
pub fn send_ethernet(dst: [u8; 6], ether_type: u16, payload: &[u8]) -> bool {
    let src = get_local_mac();

    // Ethernet заголовок: 14 байт
    let mut frame = alloc::vec![0u8; 14 + payload.len()];
    frame[0..6].copy_from_slice(&dst);
    frame[6..12].copy_from_slice(&src);
    frame[12..14].copy_from_slice(&ether_type.to_be_bytes());
    frame[14..].copy_from_slice(payload);

    let sent = if crate::drivers::e1000::get_mac().is_some() {
        crate::drivers::e1000::send_packet(&frame)
    } else if crate::drivers::rtl8139::get_mac().is_some() {
        crate::drivers::rtl8139::send_packet(&frame)
    } else {
        crate::drivers::virtio_net::send_packet(&frame)
    };
    if sent {
        TX_PACKETS.fetch_add(1, Ordering::Relaxed);
        TX_BYTES.fetch_add(frame.len() as u64, Ordering::Relaxed);
    }
    sent
}

/// Получить данные из ARP таблицы (для ifconfig)
pub fn get_arp_table() -> alloc::vec::Vec<arp::ArpEntry> {
    let mut table = arp::ARP_TABLE.lock();
    arp::expire(&mut table);
    table.clone()
}

/// Обработать входящий Ethernet кадр
pub fn handle_ethernet(frame: &[u8]) {
    if frame.len() < 14 {
        return;
    }
    RX_PACKETS.fetch_add(1, Ordering::Relaxed);
    RX_BYTES.fetch_add(frame.len() as u64, Ordering::Relaxed);

    let dst_mac = [frame[0], frame[1], frame[2], frame[3], frame[4], frame[5]];
    let src_mac = [frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]];
    let ether_type = u16::from_be_bytes([frame[12], frame[13]]);

    // Проверяем, адресован ли нам (unicast или broadcast)
    let local_mac = get_local_mac();
    let is_broadcast = dst_mac == [0xFF; 6];
    let is_ours = dst_mac == local_mac;

    if !is_broadcast && !is_ours {
        return;
    }

    let payload = &frame[14..];

    match ether_type {
        0x0806 => { // ARP
            arp::handle_arp(payload);
        }
        0x0800 => { // IPv4
            ip::handle_ip(payload);
        }
        _ => {
            // Игнорируем другие протоколы
        }
    }
}

/// Один цикл опроса e1000 на наличие входящих пакетов
pub fn poll_recv_once() {
    if !NET_INITIALIZED.load(Ordering::Relaxed) {
        return;
    }

    let mut buf = [0u8; 2048];
    for _ in 0..64 {
        let Some(len) = recv_driver_packet(&mut buf) else { break };
        handle_ethernet(&buf[..len]);
    }
}

/// Полный цикл опроса (вызывается из shell loop)
pub fn poll_recv() {
    if !NET_INITIALIZED.load(Ordering::Relaxed) {
        return;
    }

    let mut buf = [0u8; 2048];
    if let Some(len) = recv_driver_packet(&mut buf) {
        handle_ethernet(&buf[..len]);
    }
}

fn recv_driver_packet(buf: &mut [u8]) -> Option<usize> {
    if crate::drivers::e1000::get_mac().is_some() {
        crate::drivers::e1000::recv_packet(buf)
    } else if crate::drivers::rtl8139::get_mac().is_some() {
        crate::drivers::rtl8139::recv_packet(buf)
    } else {
        crate::drivers::virtio_net::recv_packet(buf)
    }
}
