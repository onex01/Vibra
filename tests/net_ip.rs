#![allow(dead_code)]

extern crate alloc;
pub use std::println;

mod net {
    pub mod ip {
        include!("../kernel/src/net/ip.rs");
    }
    pub fn get_local_ip() -> [u8; 4] { [10, 0, 2, 15] }
    pub fn get_gateway() -> [u8; 4] { [10, 0, 2, 2] }
    pub fn get_subnet_mask() -> [u8; 4] { [255, 255, 255, 0] }
    pub fn get_local_mac() -> [u8; 6] { [0; 6] }
    pub fn send_ethernet(_: [u8; 6], _: u16, _: &[u8]) {}
    pub mod arp {
        pub fn resolve(_: [u8; 4], _: [u8; 6], _: [u8; 4]) -> Option<[u8; 6]> { None }
    }
    pub mod icmp {
        pub fn handle_icmp(_: [u8; 4], _: [u8; 4], _: &[u8]) {}
    }
}

use net::ip;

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
