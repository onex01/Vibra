#![allow(dead_code)]
extern crate alloc;
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}, Mutex};
static TEST: Mutex<()> = Mutex::new(());
static NOW: AtomicU64 = AtomicU64::new(0);
static SENT: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static FAIL: AtomicBool = AtomicBool::new(false);
static BOUND: AtomicBool = AtomicBool::new(false);
static BOOT: Mutex<(usize, Vec<u8>)> = Mutex::new((0, Vec::new()));
static SHELL: Mutex<(usize, Vec<u8>)> = Mutex::new((0, Vec::new()));
mod timer { pub fn uptime_ms() -> u64 { super::NOW.load(super::Relaxed) } }
mod boot_log {
    pub fn first_cursor() -> usize { super::BOOT.lock().unwrap().0 }
    pub fn session_first_cursor() -> usize { super::SHELL.lock().unwrap().0 }
    fn read(log: &super::Mutex<(usize, Vec<u8>)>, cursor: usize, out: &mut [u8]) -> (usize, usize) {
        let log = log.lock().unwrap();
        let start = cursor.max(log.0);
        let at = start.saturating_sub(log.0).min(log.1.len());
        let count = out.len().min(log.1.len()-at);
        out[..count].copy_from_slice(&log.1[at..at+count]);
        (count, start+count)
    }
    pub fn read_chunk(c: usize, out: &mut [u8]) -> (usize, usize) { read(&super::BOOT,c,out) }
    pub fn session_read_chunk(c: usize, out: &mut [u8]) -> (usize, usize) { read(&super::SHELL,c,out) }
}
#[path = "../kernel/src/net"]
mod net {
    pub fn get_local_ip() -> [u8; 4] { [10,0,2,15] }
    pub fn get_subnet_mask() -> [u8; 4] { [255,255,255,0] }
    pub fn is_initialized() -> bool { true }
    pub mod udp {
        pub struct Socket;
        impl Socket {
            pub fn bind(_: u16) -> Result<Self, ()> {
                if crate::BOUND.swap(true, crate::Relaxed) { Err(()) } else { Ok(Self) }
            }
            pub fn send_to_nonblocking(&self, _: [u8;4], _:u16, bytes:&[u8]) -> Result<(),()> {
                // Deliberately reenter, as ARP does, and inspect STATE outside lock.
                super::netlog::poll();
                assert!(super::netlog::status().is_some());
                if crate::FAIL.load(crate::Relaxed) { Err(()) } else {
                    crate::SENT.lock().unwrap().push(bytes.to_vec()); Ok(())
                }
            }
        }
        impl Drop for Socket { fn drop(&mut self) { crate::BOUND.store(false,crate::Relaxed); } }
    }
    #[path = "netlog.rs"]
    pub mod netlog;
}
use net::netlog::*;
fn reset() {
    stop(); NOW.store(0,Relaxed); FAIL.store(false,Relaxed);
    SENT.lock().unwrap().clear(); *BOOT.lock().unwrap()=(0,vec![]); *SHELL.lock().unwrap()=(0,vec![]);
}
fn tick() { NOW.fetch_add(10,Relaxed); poll(); }
#[test]
fn encoding_is_lossless_bounded_and_printable() {
    let bytes:Vec<u8>=(0..=255).collect();
    let msg=encode(42,true,usize::MAX,usize::MAX,&bytes);
    assert!(msg.starts_with("<134>1 - vibra kernel - LOG - run=000000000000002a stream=shell "));
    assert!(msg.len() <= 576);
    let hex=msg.split("hex=").nth(1).unwrap(); assert_eq!(hex.len(),CHUNK*2);
    let decoded:Vec<u8>=(0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i+2],16).unwrap()).collect();
    assert_eq!(decoded,bytes[..CHUNK]); assert!(msg.bytes().all(|b| (32..=126).contains(&b)));
}
#[test]
fn history_follow_fairness_stop_restart_and_invalid_targets() {
    let _lock=TEST.lock().unwrap(); reset();
    for ip in [[0;4],[127,0,0,1],[224,0,0,1],[255;4],[10,0,2,255],[10,0,2,15]] {
        assert_eq!(start(ip,5514),Err(Error::InvalidDestination));
    }
    assert_eq!(start([10,0,2,2],0),Err(Error::InvalidDestination));
    *BOOT.lock().unwrap()=(0,vec![b'b';400]); *SHELL.lock().unwrap()=(0,b"history".to_vec());
    start([10,0,2,2],5514).unwrap(); let run=status().unwrap().run;
    assert_eq!(start([10,0,2,2],5514),Err(Error::AlreadyRunning));
    poll(); poll(); assert_eq!(SENT.lock().unwrap().len(),1);
    tick(); assert!(String::from_utf8_lossy(&SENT.lock().unwrap()[1]).contains("stream=shell"));
    for _ in 0..4 {tick();} assert_eq!(status().unwrap().boot_cursor,400);
    SHELL.lock().unwrap().1.extend_from_slice(b"live"); tick();
    assert_eq!(status().unwrap().shell_cursor,11);
    assert_eq!(status().unwrap().bytes,411);
    stop(); assert!(!BOUND.load(Relaxed)); let count=SENT.lock().unwrap().len(); tick();
    assert_eq!(SENT.lock().unwrap().len(),count);
    start([10,0,2,2],5514).unwrap(); assert_ne!(status().unwrap().run,run); stop();
}
#[test]
fn failures_retry_same_bytes_without_advancing_and_track_overwrite() {
    let _lock=TEST.lock().unwrap(); reset();
    *BOOT.lock().unwrap()=(0,b"old".to_vec()); start([10,0,2,2],5514).unwrap();
    FAIL.store(true,Relaxed); poll(); assert_eq!(status().unwrap().boot_cursor,0);
    assert_eq!(status().unwrap().failures,1); tick(); assert_eq!(status().unwrap().failures,1);
    *BOOT.lock().unwrap()=(50,b"new".to_vec()); FAIL.store(false,Relaxed); NOW.store(1000,Relaxed); poll();
    let s=status().unwrap(); assert_eq!(s.boot_cursor,53); assert_eq!(s.overwritten,50);
    let sent=SENT.lock().unwrap(); let msg=String::from_utf8_lossy(&sent[0]);
    assert!(msg.contains("offset=50 lost=50 hex=6e6577")); drop(sent); stop();
}
