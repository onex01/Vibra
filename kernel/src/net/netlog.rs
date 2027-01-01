//! Opt-in RFC 5424 UDP export of the retained boot and shell byte streams.
//! Poll only from task context. No network or filesystem I/O under STATE.
use alloc::{format, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;
use super::udp::Socket;

pub const CHUNK: usize = 192;
const SOURCE_PORT: u16 = 5515;
const INTERVAL_MS: u64 = 10;
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
static POLLING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

struct State {
    socket: Arc<Socket>,
    status: Status,
    next_ms: u64,
    shell_next: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub destination: [u8; 4],
    pub port: u16,
    pub run: u64,
    pub boot_cursor: usize,
    pub shell_cursor: usize,
    pub packets: u64,
    pub bytes: u64,
    /// Bytes overwritten in RAM before they could be sent. UDP losses are unknown.
    pub overwritten: u64,
    pub failures: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error { InvalidDestination, NetworkUnavailable, AlreadyRunning, SourcePortBusy }

pub fn start(destination: [u8; 4], port: u16) -> Result<(), Error> {
    let mask = u32::from_be_bytes(super::get_subnet_mask());
    let local = u32::from_be_bytes(super::get_local_ip());
    let directed_broadcast = mask != u32::MAX
        && u32::from_be_bytes(destination) == (local & mask) | !mask;
    if directed_broadcast || port == 0 || destination[0] == 0 || destination[0] == 127 || destination[0] >= 224
        || destination == [255; 4] || destination == super::get_local_ip() {
        return Err(Error::InvalidDestination);
    }
    if !super::is_initialized() || super::get_local_ip() == [0; 4] {
        return Err(Error::NetworkUnavailable);
    }
    if STATE.lock().is_some() { return Err(Error::AlreadyRunning); }
    let socket = Arc::new(Socket::bind(SOURCE_PORT).map_err(|_| Error::SourcePortBusy)?);
    let status = Status {
        destination, port, run: NEXT_RUN.fetch_add(1, Ordering::Relaxed),
        boot_cursor: crate::boot_log::first_cursor(),
        shell_cursor: crate::boot_log::session_first_cursor(),
        packets: 0, bytes: 0, overwritten: 0, failures: 0,
    };
    *STATE.lock() = Some(State { socket, status, next_ms: 0, shell_next: false });
    Ok(())
}

pub fn stop() { let previous = STATE.lock().take(); drop(previous); }
pub fn status() -> Option<Status> { STATE.lock().as_ref().map(|s| s.status) }

/// ASCII-only syslog MSG with byte offsets and hex preserves even split UTF-8.
/// The run number distinguishes reconfiguration during this boot.
pub fn encode(run: u64, shell: bool, offset: usize, lost: usize, bytes: &[u8]) -> alloc::string::String {
    let stream = if shell { "shell" } else { "boot" };
    let mut text = format!("<134>1 - vibra kernel - LOG - run={run:016x} stream={stream} offset={offset} lost={lost} hex=");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes.iter().take(CHUNK) {
        text.push(HEX[usize::from(byte >> 4)] as char);
        text.push(HEX[usize::from(byte & 15)] as char);
    }
    text
}

/// One datagram per interval. Reentry from ARP polling returns immediately.
pub fn poll() {
    if POLLING.swap(true, Ordering::Acquire) { return; }
    struct Guard;
    impl Drop for Guard { fn drop(&mut self) { POLLING.store(false, Ordering::Release); } }
    let _guard = Guard;
    let now = crate::timer::uptime_ms();
    let (socket, status, shell_first) = {
        let mut state = STATE.lock();
        let Some(state) = state.as_mut() else { return };
        if now < state.next_ms { return; }
        state.next_ms = now.saturating_add(INTERVAL_MS);
        (state.socket.clone(), state.status, state.shell_next)
    };
    let mut bytes = [0; CHUNK];
    let mut pending = None;
    for shell in [shell_first, !shell_first] {
        let cursor = if shell { status.shell_cursor } else { status.boot_cursor };
        let (size, end) = if shell {
            crate::boot_log::session_read_chunk(cursor, &mut bytes)
        } else { crate::boot_log::read_chunk(cursor, &mut bytes) };
        if size != 0 {
            let offset = end - size;
            pending = Some((shell, size, end, offset, offset.saturating_sub(cursor)));
            break;
        }
    }
    let Some((shell, size, end, offset, lost)) = pending else { return };
    let message = encode(status.run, shell, offset, lost, &bytes[..size]);
    // An ARP cache miss returns immediately. No STATE or log lock is held.
    let sent = socket.send_to_nonblocking(status.destination, status.port, message.as_bytes()).is_ok();
    let mut state = STATE.lock();
    let Some(state) = state.as_mut().filter(|s| s.status.run == status.run) else { return };
    if sent {
        if shell { state.status.shell_cursor = end; } else { state.status.boot_cursor = end; }
        state.status.overwritten = state.status.overwritten.saturating_add(lost as u64);
        state.status.packets = state.status.packets.saturating_add(1);
        state.status.bytes = state.status.bytes.saturating_add(size as u64);
        state.shell_next = !shell;
    } else {
        state.status.failures = state.status.failures.saturating_add(1);
        state.next_ms = crate::timer::uptime_ms().saturating_add(1000);
    }
}
