#![allow(dead_code)]

extern crate alloc;
#[path="../kernel/src/random.rs"] mod random;
pub use std::println;

mod net {
    pub mod profile { include!("../kernel/src/net/profile.rs"); }
    pub mod ip {
        include!("../kernel/src/net/ip.rs");
    }
    pub fn get_local_ip() -> [u8; 4] { [10, 0, 2, 15] }
    pub fn get_gateway() -> [u8; 4] { [10, 0, 2, 2] }
    pub fn get_subnet_mask() -> [u8; 4] { [255, 255, 255, 0] }
    pub fn get_local_mac() -> [u8; 6] { [0; 6] }
    pub mod udp { include!("../kernel/src/net/udp.rs"); }
    pub mod tcp_server { include!("../kernel/src/net/tcp_server.rs"); }
    pub mod tcp { include!("../kernel/src/net/tcp.rs"); }
    pub mod http { include!("../kernel/src/net/http.rs"); }
    pub mod dhcp { include!("../kernel/src/net/dhcp.rs"); }
    pub mod dns { include!("../kernel/src/net/dns.rs"); }
    pub mod arp { include!("../kernel/src/net/arp.rs"); }
    std::thread_local! { pub static FRAME: std::cell::RefCell<Vec<u8>> = Default::default(); }
    std::thread_local! { pub static TCP_TX: std::cell::Cell<Option<fn(&[u8])>> = const { std::cell::Cell::new(None) }; }
    pub fn send_ethernet(_: [u8; 6], kind: u16, data: &[u8]) -> bool {
        if kind == 0x0800 && data[9] == 6 {
            TCP_TX.with(|cb| if let Some(f) = cb.get() { f(&data[20..]); });
        }
        FRAME.with(|f| *f.borrow_mut() = data.to_vec());
        true
    }
    std::thread_local! { pub static RX_POLLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    pub fn poll_recv() {
        RX_POLLS.with(|p| p.set(p.get()+1));
        arp::add_entry(get_gateway(), [2,1,2,3,4,5]);
    }
    pub mod icmp {
        include!("../kernel/src/net/icmp.rs");
    }
}

use net::ip;
static ARP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn malformed_ipv4_lengths_are_rejected_without_panicking() {
    let mut packet = [0u8; 60];
    packet[0] = 0x46; // IHL=24 bytes
    packet[2..4].copy_from_slice(&20u16.to_be_bytes()); // total < IHL
    ip::handle_ip(&packet);

    packet[0] = 0x44; // IHL below minimum
    packet[2..4].copy_from_slice(&24u16.to_be_bytes());
    ip::handle_ip(&packet);

    packet[0] = 0x4f; // header claims 60 bytes
    packet[2..4].copy_from_slice(&60u16.to_be_bytes());
    ip::handle_ip(&packet[..40]);
}

#[test]
fn ipv4_checksum_covers_odd_and_even_inputs() {
    assert_eq!(ip::internet_checksum(&[]), 0xffff);
    assert_eq!(ip::internet_checksum(&[0, 0]), 0xffff);
    assert_eq!(ip::internet_checksum(&[0, 0, 1]), 0xfeff);
}

fn poll_cancel() -> bool { false }
mod timer {
    pub static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub fn uptime_ms() -> u64 { NOW.load(std::sync::atomic::Ordering::Relaxed) }
    pub struct Deadline(u32);
    pub fn deadline_ms(_: u64) -> Deadline { Deadline(12) }
    impl Deadline {
        pub fn expired(&mut self) -> bool { self.0 -= 1; self.0 == 0 }
    }
}

#[test]
fn arp_polls_rx_expires_and_evicts() {
    let _guard = ARP_TEST.lock().unwrap();
    use net::arp::*;
    assert_eq!(resolve(net::get_gateway(), [0; 6], net::get_local_ip()), Some([2,1,2,3,4,5]));
    for i in 1..=70 { add_entry([10, 1, 1, i], [2; 6]); }
    assert_eq!(ARP_TABLE.lock().len(), 64);
    timer::NOW.store(60_000, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(resolve([10, 1, 1, 70], [0; 6], net::get_local_ip()), None);
}

#[test]
fn udp_ipv4_roundtrip_validates_checksum_options_fragments_and_queue() {
    use net::udp::*;
    let tx = Socket::bind(50001).unwrap();
    let rx = Socket::bind(50002).unwrap();
    assert!(matches!(Socket::bind(50002), Err(Error::InUse)));
    assert_eq!(tx.send_to([255;4], 50002, &[0;1473]), Err(Error::TooLarge));
    tx.send_to([255;4], 50002, b"hello").unwrap();
    let mut p = net::FRAME.with(|f| f.borrow().clone());
    assert_eq!(&p[6..8], &[0x40,0]);
    assert_eq!(ip::internet_checksum(&p[..20]), 0);
    let mut pseudo = p[12..20].to_vec();
    pseudo.extend([0,17,0,13]);
    pseudo.extend_from_slice(&p[20..]);
    assert_eq!(ip::internet_checksum(&pseudo), 0);
    ip::handle_ip(&p);
    let d = rx.recv().unwrap();
    assert_eq!((d.source, d.port, d.payload.as_slice()), (net::get_local_ip(), 50001, &b"hello"[..]));
    p[28] ^= 1;
    ip::handle_ip(&p);
    assert!(rx.recv().is_none());
    p[28] ^= 1;
    p.splice(20..20, [1,1,0,0]);
    p[0] = 0x46;
    p[3] += 4;
    for flags in [0x2000u16, 1, 0x8000, 0] {
        p[6..8].copy_from_slice(&flags.to_be_bytes());
        p[10..12].fill(0);
        let sum = ip::internet_checksum(&p[..24]);
        p[10..12].copy_from_slice(&sum.to_be_bytes());
        ip::handle_ip(&p);
        assert_eq!(rx.recv().is_some(), flags == 0);
    }
    for _ in 0..10 { ip::handle_ip(&p); }
    assert_eq!(std::iter::from_fn(|| rx.recv()).count(), 8);
    drop(rx);
    assert!(Socket::bind(50002).is_ok());
}

#[test]
fn nonblocking_udp_arp_miss_returns_without_polling_and_retries_from_cache() {
    let _guard = ARP_TEST.lock().unwrap();
    let target = [10,0,2,77];
    net::arp::ARP_TABLE.lock().retain(|e| e.ip != target);
    net::RX_POLLS.with(|p| p.set(0));
    let socket = net::udp::Socket::bind(50009).unwrap();
    assert_eq!(socket.send_to_nonblocking(target,5514,b"log"), Err(net::udp::Error::NoRoute));
    assert_eq!(net::RX_POLLS.with(|p| p.get()),0);
    net::FRAME.with(|f| assert_eq!(f.borrow().len(),28));
    net::arp::add_entry(target,[2,7,7,7,7,7]);
    socket.send_to_nonblocking(target,5514,b"log").unwrap();
    net::FRAME.with(|f| {
        let f=f.borrow(); assert_eq!(f[9],17); assert_eq!(&f[16..20], &target);
        assert_eq!(ip::internet_checksum(&f[..20]),0);
        assert_eq!(&f[28..],b"log");
    });
    assert_eq!(net::RX_POLLS.with(|p| p.get()),0);
}

#[test]
fn incoming_echo_arp_miss_never_polls_and_cached_sender_gets_reply() {
    let _guard = ARP_TEST.lock().unwrap();
    let sender = [10,0,2,78];
    net::arp::ARP_TABLE.lock().retain(|entry| entry.ip != sender);
    net::RX_POLLS.with(|p| p.set(0));
    let mut request = vec![8,0,0,0,0x12,0x34,0,7];
    request.extend_from_slice(b"incoming-echo");
    let checksum = ip::internet_checksum(&request);
    request[2..4].copy_from_slice(&checksum.to_be_bytes());
    net::icmp::handle_icmp(sender,net::get_local_ip(),&request);
    assert_eq!(net::RX_POLLS.with(|p| p.get()),0);
    net::FRAME.with(|f| assert_eq!(f.borrow().len(),28));
    net::arp::add_entry(sender,[2,0,0,0,0,78]);
    net::icmp::handle_icmp(sender,net::get_local_ip(),&request);
    net::FRAME.with(|f| {
        let frame=f.borrow(); assert_eq!(frame[9],1);
        assert_eq!(&frame[12..16],&net::get_local_ip()); assert_eq!(&frame[16..20],&sender);
        assert_eq!(ip::internet_checksum(&frame[..20]),0);
        let reply=&frame[20..]; assert_eq!(reply[0],0);
        assert_eq!(ip::internet_checksum(reply),0); assert_eq!(&reply[4..],&request[4..]);
    });
    assert_eq!(net::RX_POLLS.with(|p| p.get()),0);
}
