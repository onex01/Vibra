#![allow(dead_code)]
extern crate alloc;
mod random {
    pub static FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(200);
    pub fn fill(bytes: &mut [u8]) -> Result<(), ()> {
        if FAIL.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(());
        }
        bytes.copy_from_slice(
            &NEXT
                .fetch_add(100, std::sync::atomic::Ordering::Relaxed)
                .to_ne_bytes(),
        );
        Ok(())
    }
}
mod timer {
    pub static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub fn uptime_ms() -> u64 {
        NOW.load(std::sync::atomic::Ordering::Relaxed)
    }
}
mod net {
    pub fn get_local_ip() -> [u8; 4] {
        [10, 0, 2, 15]
    }
    pub mod profile {
        include!("../kernel/src/net/profile.rs");
    }
    pub mod tcp {
        pub fn client_active() -> bool {
            false
        }
    }
    pub mod ip {
        pub const IP_PROTO_TCP: u8 = 6;
        pub fn internet_checksum(bytes: &[u8]) -> u16 {
            let mut sum = 0u32;
            for pair in bytes.chunks(2) {
                sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
            }
            while sum >> 16 != 0 {
                sum = (sum & 0xffff) + (sum >> 16);
            }
            !(sum as u16)
        }
        pub fn send_ip(addr: [u8; 4], _: u8, p: &[u8]) -> bool {
            if super::FAIL_SEND.load(std::sync::atomic::Ordering::Relaxed) {
                return false;
            }
            super::OUT.lock().unwrap().push((addr, p.to_vec()));
            true
        }
    }
    pub static FAIL_SEND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub static OUT: std::sync::Mutex<Vec<([u8; 4], Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
    pub mod tcp_server {
        include!("../kernel/src/net/tcp_server.rs");
    }
}
use net::tcp_server::*;
const REMOTE: [u8; 4] = [10, 0, 2, 2];
const LOCAL: [u8; 4] = [10, 0, 2, 15];
static TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn checksum(bytes: &[u8]) -> u16 {
    let mut pseudo = Vec::from(REMOTE);
    pseudo.extend(LOCAL);
    pseudo.extend([0, 6]);
    pseudo.extend((bytes.len() as u16).to_be_bytes());
    pseudo.extend(bytes);
    net::ip::internet_checksum(&pseudo)
}
fn packet(seq: u32, ack: u32, flags: u8, window: u16, data: &[u8]) -> Vec<u8> {
    let mut p = vec![0; 20 + data.len()];
    p[..2].copy_from_slice(&50000u16.to_be_bytes());
    p[2..4].copy_from_slice(&22u16.to_be_bytes());
    p[4..8].copy_from_slice(&seq.to_be_bytes());
    p[8..12].copy_from_slice(&ack.to_be_bytes());
    p[12] = 0x50;
    p[13] = flags;
    p[14..16].copy_from_slice(&window.to_be_bytes());
    p[20..].copy_from_slice(data);
    let sum = checksum(&p);
    p[16..18].copy_from_slice(&sum.to_be_bytes());
    p
}
fn rx(seq: u32, ack: u32, flags: u8, data: &[u8]) {
    receive(REMOTE, LOCAL, &packet(seq, ack, flags, 16384, data));
}
fn take() -> Vec<u8> {
    poll();
    net::OUT.lock().unwrap().pop().expect("outgoing segment").1
}
fn now(ms: u64) {
    timer::NOW.store(ms, std::sync::atomic::Ordering::Relaxed);
}
fn setup() {
    random::FAIL.store(false, std::sync::atomic::Ordering::Relaxed);
    net::FAIL_SEND.store(false, std::sync::atomic::Ordering::Relaxed);
    stop();
    net::OUT.lock().unwrap().clear();
    now(0);
    listen_with_seq(22, 100).unwrap();
}
fn connected() {
    setup();
    rx(1000, 0, 2, &[]);
    assert_eq!(status().unwrap().state, State::SynReceived);
    let syn = take();
    assert_eq!(syn[13], 0x12);
    assert_eq!(&syn[8..12], &1001u32.to_be_bytes());
    rx(1001, 101, 16, &[]);
    assert!(is_connected());
}
#[test]
fn handshake_stream_retransmit_duplicate_fin_and_relisten() {
    let _guard = TEST.lock().unwrap();
    connected();
    assert_eq!(listen(22), Err(Error::Busy));
    rx(1001, 101, 24, b"abc");
    rx(1001, 101, 24, b"abc");
    let mut readbuf = [0; 10];
    assert_eq!(read(&mut readbuf).unwrap(), 3);
    assert_eq!(&readbuf[..3], b"abc");
    assert_eq!(read(&mut readbuf).unwrap(), 0);
    let ack = take();
    assert_eq!(&ack[8..12], &1004u32.to_be_bytes());
    assert_eq!(write(b"answer").unwrap(), 6);
    let first = take();
    assert_eq!(&first[20..], b"answer");
    assert_eq!(&first[4..8], &101u32.to_be_bytes());
    now(2000);
    let retry = take();
    assert_eq!(retry, first);
    rx(1004, 107, 16, &[]);
    assert_eq!(status().unwrap().queued, 0);
    close();
    let fin = take();
    assert_eq!(fin[13], 17);
    rx(1004, 108, 17, &[]);
    let ack = take();
    assert_eq!(&ack[8..12], &1005u32.to_be_bytes());
    assert_eq!(status().unwrap().state, State::TimeWait);
    now(4001);
    poll();
    assert_eq!(status().unwrap().state, State::Listening);
    stop();
}
#[test]
fn malformed_spoofed_and_out_of_order_segments_are_ignored() {
    let _guard = TEST.lock().unwrap();
    connected();
    let mut corrupt = packet(1001, 101, 24, 1000, b"bad");
    corrupt[20] ^= 1;
    receive(REMOTE, LOCAL, &corrupt);
    assert_eq!(status().unwrap().received, 0);
    receive([10, 0, 2, 3], LOCAL, &packet(1001, 101, 24, 1000, b"bad"));
    rx(1002, 101, 24, b"later");
    rx(1001, 999, 24, b"bad ack");
    rx(1002, 101, 4, &[]);
    assert!(is_connected());
    assert_eq!(status().unwrap().received, 0);
    rx(1001, 101, 24, b"valid");
    let mut out = [0; 10];
    assert_eq!(read(&mut out).unwrap(), 5);
    assert_eq!(&out[..5], b"valid");
    stop();
}
#[test]
fn send_backpressure_receive_window_and_abort_are_bounded() {
    let _guard = TEST.lock().unwrap();
    connected();
    let bytes = vec![5; 20000];
    assert_eq!(write(&bytes).unwrap(), 16384);
    assert_eq!(write(b"overflow").unwrap(), 0);
    let _ = take();
    assert_eq!(write(b"still full").unwrap(), 0);
    let mut seq = 1001;
    for _ in 0..11 {
        rx(seq, 101, 24, &[6; 1440]);
        seq += 1440;
    }
    rx(seq, 101, 24, &[6; 600]);
    assert_eq!(status().unwrap().received, 15840);
    rx(seq, 101, 24, &[6; 544]);
    assert_eq!(status().unwrap().received, 16384);
    let mut b = [0; 16384];
    assert_eq!(read(&mut b).unwrap(), 16384);
    rx(seq + 544, 101, 24, b"next");
    assert_eq!(read(&mut b).unwrap(), 4);
    assert_eq!(&b[..4], b"next");
    abort();
    assert_eq!(status().unwrap().state, State::Listening);
    stop();
}
#[test]
fn handshake_exhaustion_returns_to_listener_and_does_not_establish_on_wrong_ack() {
    let _guard = TEST.lock().unwrap();
    setup();
    rx(1000, 0, 2, &[]);
    let _ = take();
    rx(1001, 100, 16, &[]);
    assert!(!is_connected());
    for at in [2000, 6000, 13000, 26000, 40000] {
        now(at);
        poll();
    }
    assert_eq!(status().unwrap().state, State::Listening);
    stop();
}
#[test]
fn sequence_wrap_and_peer_half_close_deliver_bytes_once() {
    let _guard = TEST.lock().unwrap();
    setup();
    rx(u32::MAX - 1, 0, 2, &[]);
    let _ = take();
    rx(u32::MAX, 101, 16, &[]);
    rx(u32::MAX, 101, 25, b"abc");
    assert!(remote_closed());
    let mut b = [0; 4];
    assert_eq!(read(&mut b).unwrap(), 3);
    assert_eq!(&b[..3], b"abc");
    assert_eq!(write(b"bye").unwrap(), 3);
    let sent = take();
    assert_eq!(&sent[8..12], &3u32.to_be_bytes());
    rx(3, 104, 16, &[]);
    close();
    let _ = take();
    rx(3, 105, 16, &[]);
    assert_eq!(status().unwrap().state, State::TimeWait);
    stop();
}

#[test]
fn partial_ack_retransmits_only_suffix_and_overlap_delivers_only_new_bytes() {
    let _guard = TEST.lock().unwrap();
    connected();
    write(b"abcdef").unwrap();
    let _ = take();
    rx(1001, 104, 16, &[]);
    assert_eq!(status().unwrap().queued, 3);
    now(1000);
    let suffix = take();
    assert_eq!(&suffix[4..8], &104u32.to_be_bytes());
    assert_eq!(&suffix[20..], b"def");
    rx(1001, 107, 24, b"abc");
    rx(1002, 107, 24, b"bcdef");
    let mut b = [0; 10];
    assert_eq!(read(&mut b).unwrap(), 6);
    assert_eq!(&b[..6], b"abcdef");
    stop();
}
#[test]
fn entropy_failure_leaves_reaccepted_listener_idle_and_uses_fresh_isn() {
    let _guard = TEST.lock().unwrap();
    connected();
    abort();
    net::OUT.lock().unwrap().clear();
    random::FAIL.store(true, std::sync::atomic::Ordering::Relaxed);
    rx(2000, 0, 2, &[]);
    assert_eq!(status().unwrap().state, State::Listening);
    poll();
    assert!(net::OUT.lock().unwrap().is_empty());
    random::FAIL.store(false, std::sync::atomic::Ordering::Relaxed);
    rx(2000, 0, 2, &[]);
    let syn = take();
    assert_ne!(&syn[4..8], &100u32.to_be_bytes());
    stop();
}
#[test]
fn failed_transmission_is_not_acknowledgeable_and_can_be_retried() {
    let _guard = TEST.lock().unwrap();
    connected();
    write(b"abc").unwrap();
    net::FAIL_SEND.store(true, std::sync::atomic::Ordering::Relaxed);
    poll();
    rx(1001, 104, 16, &[]);
    assert_eq!(status().unwrap().queued, 3);
    net::FAIL_SEND.store(false, std::sync::atomic::Ordering::Relaxed);
    let sent = take();
    assert_eq!(&sent[20..], b"abc");
    rx(1001, 104, 16, &[]);
    assert_eq!(status().unwrap().queued, 0);
    stop();
}

#[test]
fn zero_window_probes_preserve_queue_and_reopen_sending() {
    let _guard = TEST.lock().unwrap();
    connected();
    receive(REMOTE, LOCAL, &packet(1001, 101, 16, 0, &[]));
    write(b"abc").unwrap();
    let probe = take();
    assert_eq!(&probe[4..8], &100u32.to_be_bytes());
    assert_eq!(status().unwrap().queued, 3);
    now(30_000);
    let _ = take();
    assert!(is_connected());
    assert_eq!(status().unwrap().queued, 3);
    receive(REMOTE, LOCAL, &packet(1001, 101, 16, 16384, &[]));
    let body = take();
    assert_eq!(&body[20..], b"abc");
    stop();
}
#[test]
fn failed_retransmission_keeps_original_sent_bytes_acknowledgeable() {
    let _guard = TEST.lock().unwrap();
    connected();
    write(b"abc").unwrap();
    let _ = take();
    now(2000);
    net::FAIL_SEND.store(true, std::sync::atomic::Ordering::Relaxed);
    poll();
    rx(1001, 104, 16, &[]);
    assert_eq!(status().unwrap().queued, 0);
    stop();
}
#[test]
fn time_wait_acknowledges_only_retransmitted_fin() {
    let _guard = TEST.lock().unwrap();
    connected();
    close();
    let _ = take();
    rx(1001, 102, 17, &[]);
    let _ = take();
    assert_eq!(status().unwrap().state, State::TimeWait);
    rx(50, 102, 16, &[]);
    poll();
    assert!(net::OUT.lock().unwrap().is_empty());
    rx(1001, 102, 17, &[]);
    let ack = take();
    assert_eq!(&ack[8..12], &1002u32.to_be_bytes());
    stop();
}

#[test]
fn duplicate_syn_does_not_forget_successful_syn_ack() {
    let _guard = TEST.lock().unwrap();
    setup();
    rx(1000, 0, 2, &[]);
    let _ = take();
    rx(1000, 0, 2, &[]);
    rx(1001, 101, 16, &[]);
    assert!(is_connected());
    stop();
}
