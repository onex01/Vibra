// ARP — Address Resolution Protocol (RFC 826)
// Разрешение IP → MAC адрес.
// Таблица ARP хранит известные пары (IP, MAC).
// Запросы отправляются на broadcast FF:FF:FF:FF:FF:FF.

use alloc::vec::Vec;
use spin::Mutex;
use crate::println;

/// Формат ARP пакета (Ethernet/IPv4)
#[repr(C, packed)]
pub struct ArpPacket {
    pub hw_type: u16,      // Тип канала: 1 = Ethernet
    pub proto_type: u16,   // Тип протокола: 0x0800 = IPv4
    pub hw_len: u8,        // Длина MAC: 6
    pub proto_len: u8,     // Длина IP: 4
    pub opcode: u16,       // Операция: 1 = запрос, 2 = ответ
    pub sender_mac: [u8; 6],
    pub sender_ip: [u8; 4],
    pub target_mac: [u8; 6],
    pub target_ip: [u8; 4],
}

pub const ARP_OP_REQUEST: u16 = 1;
pub const ARP_OP_REPLY: u16 = 2;
pub const ARP_HTYPE_ETHERNET: u16 = 1;
pub const ARP_PTYPE_IPV4: u16 = 0x0800;
pub const BROADCAST_MAC: [u8; 6] = [0xFF; 6];

/// Запись в таблице ARP
#[derive(Clone, Debug)]
pub struct ArpEntry {
    pub ip: [u8; 4],
    pub mac: [u8; 6],
    updated: u64,
}

/// Таблица ARP
pub static ARP_TABLE: Mutex<Vec<ArpEntry>> = Mutex::new(Vec::new());

const CACHE_MS: u64 = 60_000;
const MAX_ENTRIES: usize = 64;
static RESOLVING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub(super) fn expire(table: &mut Vec<ArpEntry>) {
    let now = crate::timer::uptime_ms();
    table.retain(|entry| now.wrapping_sub(entry.updated) < CACHE_MS);
}

pub fn add_entry(ip: [u8; 4], mac: [u8; 6]) {
    if ip == [0; 4] || ip[0] >= 224 || mac == [0; 6] || mac[0] & 1 != 0 { return; }
    let mut table = ARP_TABLE.lock();
    expire(&mut table);
    table.retain(|entry| entry.ip != ip);
    if table.len() == MAX_ENTRIES { table.remove(0); }
    table.push(ArpEntry { ip, mac, updated: crate::timer::uptime_ms() });
}

pub(super) fn cached(ip: [u8; 4]) -> Option<[u8; 6]> {
    let mut table = ARP_TABLE.lock();
    expire(&mut table);
    table.iter().find(|entry| entry.ip == ip).map(|entry| entry.mac)
}

pub fn resolve(target_ip: [u8; 4], src_mac: [u8; 6], src_ip: [u8; 4]) -> Option<[u8; 6]> {
    use core::sync::atomic::Ordering;
    if let Some(mac) = cached(target_ip) { return Some(mac); }
    // An ICMP request received during polling must not recursively poll RX.
    if RESOLVING.swap(true, Ordering::Acquire) { return None; }
    send_arp_request(target_ip, src_mac, src_ip);
    let mut deadline = crate::timer::deadline_ms(3000);
    let result = loop {
        if let Some(mac) = cached(target_ip) { break Some(mac); }
        if deadline.expired() || crate::poll_cancel() { break None; }
        super::poll_recv();
        core::hint::spin_loop();
    };
    RESOLVING.store(false, Ordering::Release);
    result
}

/// Сформировать и отправить ARP запрос
pub fn send_arp_request(target_ip: [u8; 4], src_mac: [u8; 6], src_ip: [u8; 4]) {
    let mut packet = [0u8; 28]; // ARP payload

    // Заполняем ARP заголовок
    let arp = unsafe { &mut *(packet.as_mut_ptr() as *mut ArpPacket) };
    arp.hw_type = ARP_HTYPE_ETHERNET.to_be();
    arp.proto_type = ARP_PTYPE_IPV4.to_be();
    arp.hw_len = 6;
    arp.proto_len = 4;
    arp.opcode = ARP_OP_REQUEST.to_be();
    arp.sender_mac = src_mac;
    arp.sender_ip = src_ip;
    arp.target_mac = [0x00; 6]; // неизвестен
    arp.target_ip = target_ip;

    // Отправляем через Ethernet (ether_type 0x0806)
    super::send_ethernet(BROADCAST_MAC, 0x0806, &packet);
}

/// Сформировать и отправить ARP ответ
pub fn send_arp_reply(target_mac: [u8; 6], target_ip: [u8; 4],
                      src_mac: [u8; 6], src_ip: [u8; 4]) {
    let mut packet = [0u8; 28];

    let arp = unsafe { &mut *(packet.as_mut_ptr() as *mut ArpPacket) };
    arp.hw_type = ARP_HTYPE_ETHERNET.to_be();
    arp.proto_type = ARP_PTYPE_IPV4.to_be();
    arp.hw_len = 6;
    arp.proto_len = 4;
    arp.opcode = ARP_OP_REPLY.to_be();
    arp.sender_mac = src_mac;
    arp.sender_ip = src_ip;
    arp.target_mac = target_mac;
    arp.target_ip = target_ip;

    super::send_ethernet(target_mac, 0x0806, &packet);
}

/// Обработать входящий ARP пакет
pub fn handle_arp(payload: &[u8]) {
    if payload.len() < 28 || payload[..6] != [0, 1, 8, 0, 6, 4] {
        return;
    }

    let arp = unsafe { &*(payload.as_ptr() as *const ArpPacket) };
    let opcode = u16::from_be(arp.opcode);
    let sender_ip = arp.sender_ip;
    let sender_mac = arp.sender_mac;
    let target_ip = arp.target_ip;
    let target_mac = arp.target_mac;

    let local_ip = super::get_local_ip();
    if local_ip == [0; 4] { return; }

    match opcode {
        ARP_OP_REQUEST => {
            // Проверяем, адресован ли нам
            if target_ip == local_ip {
                println!("[ARP] Запрос от {}.{}.{}.{}", sender_ip[0], sender_ip[1], sender_ip[2], sender_ip[3]);
                // Добавляем отправителя в таблицу
                add_entry(sender_ip, sender_mac);
                // Отправляем ответ
                let mac = super::get_local_mac();
                send_arp_reply(sender_mac, sender_ip, mac, local_ip);
            }
        }
        ARP_OP_REPLY if target_ip == local_ip && target_mac == super::get_local_mac() => {
            add_entry(sender_ip, sender_mac);
        }
        _ => {}
    }
}
