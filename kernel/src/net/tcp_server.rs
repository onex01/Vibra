// Single passive TCP stream. Only poll() performs I/O, after releasing LOCK.
use super::ip::{self, IP_PROTO_TCP};
use alloc::{collections::VecDeque, vec, vec::Vec};
use spin::Mutex;
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;
const CAP: usize = 16384;
const MSS: usize = 1440;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Busy,
    InvalidPort,
    NotConnected,
    Closed,
    Entropy,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Listening,
    SynReceived,
    Established,
    Closing,
    TimeWait,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub port: u16,
    pub state: State,
    pub received: usize,
    pub queued: usize,
    pub generation: u64,
}
#[derive(Clone, Copy)]
struct Peer {
    addr: [u8; 4],
    port: u16,
}
struct Pending {
    seq: u32,
    flags: u8,
    bytes: Vec<u8>,
    sent: Option<u64>,
    tries: u8,
    retry_now: bool,
}
struct Listener {
    port: u16,
    state: State,
    peer: Option<Peer>,
    generation: u64,
    isn: Option<u32>,
    seq: u32,
    next: u32,
    window: usize,
    mss: usize,
    pending: Option<Pending>,
    ack: bool,
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
    local_fin: bool,
    remote_fin: bool,
    last: u64,
    probe: Option<u64>,
}
static LOCK: Mutex<Option<Listener>> = Mutex::new(None);
fn checksum(src: [u8; 4], dst: [u8; 4], bytes: &[u8]) -> u16 {
    let mut pseudo = [0; 12];
    pseudo[..4].copy_from_slice(&src);
    pseudo[4..8].copy_from_slice(&dst);
    pseudo[9] = IP_PROTO_TCP;
    pseudo[10..].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
    let mut sum =
        u32::from(!ip::internet_checksum(&pseudo)) + u32::from(!ip::internet_checksum(bytes));
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
struct Segment<'a> {
    peer: Peer,
    seq: u32,
    ack: u32,
    flags: u8,
    window: usize,
    mss: usize,
    data: &'a [u8],
}
fn decode<'a>(src: [u8; 4], dst: [u8; 4], p: &'a [u8], port: u16) -> Option<Segment<'a>> {
    if !(20..=1480).contains(&p.len())
        || !super::profile::unicast(src)
        || p[2..4] != port.to_be_bytes()
        || p[..2] == [0, 0]
        || checksum(src, dst, p) != 0
    {
        return None;
    }
    let header = usize::from(p[12] >> 4) * 4;
    if header < 20 || header > p.len() || p[12] & 15 != 0 || p[13] & 0x20 != 0 {
        return None;
    }
    let mut options = &p[20..header];
    let mut mss = 536;
    while let Some(&kind) = options.first() {
        match kind {
            0 => break,
            1 => options = &options[1..],
            _ => {
                let n = usize::from(*options.get(1)?);
                if n < 2 || n > options.len() {
                    return None;
                }
                if kind == 2 {
                    if n != 4 {
                        return None;
                    }
                    mss = usize::from(u16::from_be_bytes([options[2], options[3]]));
                    if mss == 0 {
                        return None;
                    }
                }
                options = &options[n..];
            }
        }
    }
    Some(Segment {
        peer: Peer {
            addr: src,
            port: u16::from_be_bytes([p[0], p[1]]),
        },
        seq: u32::from_be_bytes(p[4..8].try_into().ok()?),
        ack: u32::from_be_bytes(p[8..12].try_into().ok()?),
        flags: p[13],
        window: usize::from(u16::from_be_bytes([p[14], p[15]])),
        mss: mss.min(MSS),
        data: &p[header..],
    })
}
impl Listener {
    fn reset(&mut self, now: u64) {
        self.state = State::Listening;
        self.peer = None;
        self.pending = None;
        self.ack = false;
        self.rx.clear();
        self.tx.clear();
        self.local_fin = false;
        self.remote_fin = false;
        self.last = now;
        self.probe = None;
        self.isn = None;
    }
    fn pending(&mut self, flags: u8, bytes: Vec<u8>) {
        let seq = self.seq;
        self.seq = self
            .seq
            .wrapping_add(bytes.len() as u32 + u32::from(flags & (SYN | FIN) != 0));
        self.pending = Some(Pending {
            seq,
            flags,
            bytes,
            sent: None,
            tries: 0,
            retry_now: false,
        });
    }
    fn receive(&mut self, p: Segment<'_>, now: u64) {
        if self.state == State::Listening {
            if p.flags & (SYN | ACK | RST | FIN) != SYN || !p.data.is_empty() {
                return;
            }
            let isn = if let Some(isn) = self.isn.take() {
                isn
            } else {
                let mut bytes = [0; 4];
                if crate::random::fill(&mut bytes).is_err() {
                    return;
                }
                u32::from_ne_bytes(bytes)
            };
            self.peer = Some(p.peer);
            self.state = State::SynReceived;
            self.seq = isn;
            self.next = p.seq.wrapping_add(1);
            self.window = p.window;
            self.mss = p.mss;
            self.last = now;
            self.pending(SYN | ACK, Vec::new());
            return;
        }
        let Some(peer) = self.peer else {
            return;
        };
        if peer.addr != p.peer.addr || peer.port != p.peer.port {
            return;
        }
        if p.flags & RST != 0 {
            if p.seq == self.next {
                self.reset(now);
            }
            return;
        }
        if p.flags & SYN != 0 {
            if self.state == State::SynReceived && p.seq.wrapping_add(1) == self.next {
                if let Some(q) = self.pending.as_mut() {
                    q.retry_now = true;
                }
            }
            return;
        }
        if p.flags & ACK == 0 {
            return;
        }
        if self.state == State::TimeWait {
            // Only acknowledge an exact retransmission of the peer's FIN.
            let end = p.seq.wrapping_add(p.data.len() as u32).wrapping_add(1);
            if p.flags & FIN != 0 && end == self.next {
                self.ack = true;
            }
            return;
        }
        let ahead = p.seq.wrapping_sub(self.next) as i32;
        if ahead > 0 {
            self.ack = true;
            return;
        }
        let skip = self.next.wrapping_sub(p.seq) as usize;
        if skip > p.data.len() {
            self.ack = true;
            return;
        }
        let data = &p.data[skip..];
        if let Some(q) = self.pending.as_mut() {
            let acknowledged = p.ack.wrapping_sub(q.seq) as usize;
            let length = q.bytes.len() + usize::from(q.flags & (SYN | FIN) != 0);
            if acknowledged > length || (acknowledged != 0 && q.sent.is_none()) {
                self.ack = true;
                return;
            }
            if acknowledged == length {
                let flags = self.pending.take().unwrap().flags;
                if flags & SYN != 0 {
                    self.state = State::Established;
                    self.generation = self.generation.wrapping_add(1);
                }
                if flags & FIN != 0 {
                    self.local_fin = true;
                    if self.remote_fin {
                        self.state = State::TimeWait;
                        self.last = now;
                        return;
                    }
                }
            } else if acknowledged != 0 {
                // Keep the unacknowledged suffix at its original sequence.
                q.bytes.drain(..acknowledged);
                q.seq = p.ack;
                q.tries = 0;
                q.retry_now = true;
            }
        } else if p.ack != self.seq {
            self.ack = true;
            return;
        }
        if self.state == State::SynReceived {
            return;
        }
        self.window = p.window;
        if self.window != 0 {
            self.probe = None;
        }
        self.last = now;
        if !data.is_empty() {
            if self.remote_fin || data.len() > CAP - self.rx.len() {
                self.ack = true;
                return;
            }
            self.rx.extend(data);
            self.next = self.next.wrapping_add(data.len() as u32);
            self.ack = true;
        }
        if p.flags & FIN != 0 && !self.remote_fin {
            self.next = self.next.wrapping_add(1);
            self.remote_fin = true;
            self.ack = true;
            if self.local_fin {
                self.state = State::TimeWait;
            }
        }
    }
    fn packet(&self, seq: u32, flags: u8, data: &[u8]) -> ([u8; 4], Vec<u8>) {
        let peer = self.peer.unwrap();
        let size = if flags & SYN != 0 { 24 } else { 20 };
        let mut p = vec![0; size + data.len()];
        p[..2].copy_from_slice(&self.port.to_be_bytes());
        p[2..4].copy_from_slice(&peer.port.to_be_bytes());
        p[4..8].copy_from_slice(&seq.to_be_bytes());
        p[8..12].copy_from_slice(&self.next.to_be_bytes());
        p[12] = (size as u8 / 4) << 4;
        p[13] = flags;
        p[14..16].copy_from_slice(&((CAP - self.rx.len()) as u16).to_be_bytes());
        if size == 24 {
            p[20..24].copy_from_slice(&[2, 4, (MSS >> 8) as u8, MSS as u8]);
        }
        p[size..].copy_from_slice(data);
        let sum = checksum(super::get_local_ip(), peer.addr, &p);
        p[16..18].copy_from_slice(&sum.to_be_bytes());
        (peer.addr, p)
    }
    fn outgoing(&mut self, now: u64) -> Option<([u8; 4], Vec<u8>)> {
        if self.state == State::Listening {
            return None;
        }
        if self.state == State::TimeWait {
            if now.saturating_sub(self.last) >= 2000 {
                self.reset(now);
                return None;
            }
        } else if now.saturating_sub(self.last) >= 120_000 {
            let p = self.packet(self.seq, RST | ACK, &[]);
            self.reset(now);
            return Some(p);
        }
        // A closed peer window must not consume the retransmission budget.
        // Probe with a duplicate byte immediately before the first unsent byte.
        if self.window == 0
            && matches!(self.state, State::Established | State::Closing)
            && (!self.tx.is_empty() || self.pending.as_ref().is_some_and(|q| !q.bytes.is_empty()))
        {
            if self.probe.is_none_or(|at| now.saturating_sub(at) >= 1000) {
                self.probe = Some(now);
                let seq = self.pending.as_ref().map_or(self.seq, |q| q.seq);
                return Some(self.packet(seq.wrapping_sub(1), ACK, &[0]));
            }
        } else if let Some(q) = self.pending.as_mut() {
            if q.retry_now
                || q.sent
                    .is_none_or(|at| now.saturating_sub(at) >= (800u64 << q.tries.min(3)))
            {
                if q.tries >= 5 {
                    let p = self.packet(self.seq, RST | ACK, &[]);
                    self.reset(now);
                    return Some(p);
                }
                q.tries += 1;
                q.retry_now = false;
                q.sent = Some(now);
                let seq = q.seq;
                let flags = q.flags;
                let bytes = q.bytes.clone();
                return Some(self.packet(seq, flags, &bytes));
            }
        } else if matches!(self.state, State::Established | State::Closing) {
            let n = self.tx.len().min(self.mss).min(self.window);
            if n != 0 {
                let bytes = self.tx.drain(..n).collect();
                self.pending(ACK | PSH, bytes);
                return self.outgoing(now);
            }
            if self.state == State::Closing && self.tx.is_empty() && !self.local_fin {
                self.pending(ACK | FIN, Vec::new());
                return self.outgoing(now);
            }
        }
        if self.ack {
            self.ack = false;
            return Some(self.packet(self.seq, ACK, &[]));
        }
        None
    }
}
pub fn listen(port: u16) -> Result<(), Error> {
    let mut bytes = [0; 4];
    crate::random::fill(&mut bytes).map_err(|_| Error::Entropy)?;
    listen_with_seq(port, u32::from_ne_bytes(bytes))
}
/// Caller supplies the first sequence from its entropy source.
/// Every later connection obtains fresh entropy internally.
pub fn listen_with_seq(port: u16, isn: u32) -> Result<(), Error> {
    if port == 0 {
        return Err(Error::InvalidPort);
    }
    if super::tcp::client_active() {
        return Err(Error::Busy);
    }
    let mut slot = LOCK.lock();
    if slot.is_some() {
        return Err(Error::Busy);
    }
    *slot = Some(Listener {
        port,
        state: State::Listening,
        peer: None,
        generation: 0,
        isn: Some(isn),
        seq: 0,
        next: 0,
        window: 0,
        mss: 536,
        pending: None,
        ack: false,
        rx: VecDeque::with_capacity(CAP),
        tx: VecDeque::with_capacity(CAP),
        local_fin: false,
        remote_fin: false,
        last: crate::timer::uptime_ms(),
        probe: None,
    });
    Ok(())
}
pub fn status() -> Option<Status> {
    LOCK.lock().as_ref().map(|s| Status {
        port: s.port,
        state: s.state,
        received: s.rx.len(),
        queued: s.tx.len() + s.pending.as_ref().map_or(0, |q| q.bytes.len()),
        generation: s.generation,
    })
}
pub fn is_connected() -> bool {
    LOCK.lock()
        .as_ref()
        .is_some_and(|s| matches!(s.state, State::Established | State::Closing))
}
pub fn remote_closed() -> bool {
    LOCK.lock().as_ref().is_some_and(|s| s.remote_fin)
}
pub fn read(buffer: &mut [u8]) -> Result<usize, Error> {
    let mut guard = LOCK.lock();
    let s = guard.as_mut().ok_or(Error::NotConnected)?;
    if !matches!(s.state, State::Established | State::Closing) {
        return Err(Error::NotConnected);
    }
    let n = buffer.len().min(s.rx.len());
    for b in &mut buffer[..n] {
        *b = s.rx.pop_front().unwrap();
    }
    if n != 0 {
        s.ack = true;
    }
    Ok(n)
}
pub fn write(buffer: &[u8]) -> Result<usize, Error> {
    let mut guard = LOCK.lock();
    let s = guard.as_mut().ok_or(Error::NotConnected)?;
    if s.state != State::Established {
        return Err(Error::Closed);
    }
    let pending = s.pending.as_ref().map_or(0, |q| q.bytes.len());
    let n = buffer.len().min(CAP - s.tx.len() - pending);
    s.tx.extend(&buffer[..n]);
    Ok(n)
}
pub fn close() {
    if let Some(s) = LOCK.lock().as_mut() {
        if s.state == State::Established {
            s.state = State::Closing;
        }
    }
}
pub fn abort() {
    let packet = {
        let mut guard = LOCK.lock();
        guard.as_mut().and_then(|s| {
            if s.peer.is_some() {
                let p = s.packet(s.seq, RST | ACK, &[]);
                s.reset(crate::timer::uptime_ms());
                Some(p)
            } else {
                None
            }
        })
    };
    if let Some((addr, p)) = packet {
        let _ = ip::send_ip(addr, IP_PROTO_TCP, &p);
    }
}
pub fn stop() {
    abort();
    *LOCK.lock() = None;
}
pub fn receive(src: [u8; 4], dst: [u8; 4], bytes: &[u8]) {
    let mut guard = LOCK.lock();
    let Some(s) = guard.as_mut() else {
        return;
    };
    if dst != super::get_local_ip() || dst == [0; 4] {
        return;
    }
    if let Some(p) = decode(src, dst, bytes, s.port) {
        s.receive(p, crate::timer::uptime_ms());
    }
}
/// Called from foreground context, never from an interrupt.
pub fn poll() {
    let (packet, previous) = {
        let mut guard = LOCK.lock();
        let Some(s) = guard.as_mut() else {
            return;
        };
        let previous = s.pending.as_ref().map(|q| (q.seq, q.sent, q.tries));
        (s.outgoing(crate::timer::uptime_ms()), previous)
    };
    if let Some((addr, p)) = packet {
        if !ip::send_ip(addr, IP_PROTO_TCP, &p) {
            let mut guard = LOCK.lock();
            if let Some(s) = guard.as_mut() {
                if s.peer.is_some_and(|peer| peer.addr == addr) {
                    if let Some(q) = s.pending.as_mut() {
                        if q.seq.to_be_bytes() == p[4..8] && q.flags == p[13] {
                            let (sent, tries) = previous
                                .filter(|old| old.0 == q.seq)
                                .map_or((None, 0), |old| (old.1, old.2));
                            q.sent = sent;
                            q.tries = tries;
                            q.retry_now = true;
                        }
                    }
                    s.ack = true;
                }
            }
        }
    }
}
