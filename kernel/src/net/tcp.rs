// One foreground IPv4 client. A single short request and an ordered response
// ending in FIN. No listeners, out-of-order buffer or simultaneous clients.
use super::ip::{self, IP_PROTO_TCP};
use alloc::{collections::VecDeque, vec, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

const SYN: u8 = 2;
const FIN: u8 = 1;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;
const WINDOW: u16 = 4096;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Busy,
    NoRoute,
    Reset,
    Timeout,
    Cancelled,
    Unsupported,
    Sink,
}

#[derive(Clone, Copy)]
struct Peer {
    ip: [u8; 4],
    port: u16,
    local: u16,
}
struct Packet {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: u16,
    data: Vec<u8>,
}
struct Inbox {
    peer: Peer,
    packets: VecDeque<Packet>,
}
static INBOX: Mutex<Option<Inbox>> = Mutex::new(None);

fn checksum(src: [u8; 4], dst: [u8; 4], bytes: &[u8]) -> u16 {
    let mut pseudo = [0; 12];
    pseudo[..4].copy_from_slice(&src);
    pseudo[4..8].copy_from_slice(&dst);
    pseudo[9] = IP_PROTO_TCP;
    pseudo[10..].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
    let sum = u32::from(!ip::internet_checksum(&pseudo)) + u32::from(!ip::internet_checksum(bytes));
    !((sum & 0xffff) + (sum >> 16)) as u16
}

fn decode(src: [u8; 4], dst: [u8; 4], p: &[u8], peer: Peer) -> Option<Packet> {
    if !(20..=1480).contains(&p.len())
        || src != peer.ip
        || p[..2] != peer.port.to_be_bytes()
        || p[2..4] != peer.local.to_be_bytes()
        || checksum(src, dst, p) != 0
    {
        return None;
    }
    let start = usize::from(p[12] >> 4) * 4;
    let mut options = p.get(20..start)?;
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
                    mss = u16::from_be_bytes([options[2], options[3]]);
                }
                options = &options[n..];
            }
        }
    }
    Some(Packet {
        seq: u32::from_be_bytes(p[4..8].try_into().ok()?),
        ack: u32::from_be_bytes(p[8..12].try_into().ok()?),
        flags: p[13],
        window: u16::from_be_bytes([p[14], p[15]]),
        mss,
        data: p[start..].to_vec(),
    })
}

pub(super) fn receive(src: [u8; 4], dst: [u8; 4], bytes: &[u8]) {
    super::tcp_server::receive(src, dst, bytes);
    let mut guard = INBOX.lock();
    if let Some(inbox) = guard.as_mut() {
        if inbox.packets.len() < 8 {
            if let Some(p) = decode(src, dst, bytes, inbox.peer) {
                inbox.packets.push_back(p);
            }
        }
    }
}

struct Client {
    peer: Peer,
    seq: u32,
    next: u32,
}
impl Drop for Client {
    fn drop(&mut self) {
        *INBOX.lock() = None;
    }
}
impl Client {
    fn send(&self, flags: u8, data: &[u8]) -> Result<(), Error> {
        let size = if flags & SYN != 0 { 24 } else { 20 };
        let mut b = vec![0; size + data.len()];
        b[..2].copy_from_slice(&self.peer.local.to_be_bytes());
        b[2..4].copy_from_slice(&self.peer.port.to_be_bytes());
        b[4..8].copy_from_slice(&self.seq.to_be_bytes());
        b[8..12].copy_from_slice(&self.next.to_be_bytes());
        b[12] = (size as u8 / 4) << 4;
        b[13] = flags;
        b[14..16].copy_from_slice(&WINDOW.to_be_bytes());
        if size == 24 {
            b[20..24].copy_from_slice(&[2, 4, 5, 180]);
        }
        b[size..].copy_from_slice(data);
        let sum = checksum(super::get_local_ip(), self.peer.ip, &b);
        b[16..18].copy_from_slice(&sum.to_be_bytes());
        ip::send_ip(self.peer.ip, IP_PROTO_TCP, &b)
            .then_some(())
            .ok_or(Error::NoRoute)
    }

    // Retransmit the outstanding segment with the same sequence number.
    fn transmit(&self, flags: u8, data: &[u8]) -> Result<Packet, Error> {
        let expected = self
            .seq
            .wrapping_add(data.len() as u32 + u32::from(flags & (SYN | FIN) != 0));
        for ms in [800, 1600, 3200] {
            self.send(flags, data)?;
            let mut deadline = crate::timer::deadline_ms(ms);
            while !deadline.expired() {
                let Some(p) = poll()? else { continue };
                if p.flags & ACK == 0 || p.ack != expected {
                    continue;
                }
                if flags & SYN == 0 && p.seq != self.next {
                    continue;
                }
                if p.flags & RST != 0 {
                    return Err(Error::Reset);
                }
                if flags & SYN != 0 {
                    if p.flags & (SYN | FIN) != SYN || !p.data.is_empty() {
                        continue;
                    }
                } else if p.flags & SYN != 0 {
                    continue;
                }
                return Ok(p);
            }
        }
        Err(Error::Timeout)
    }

    fn run(&mut self, request: &[u8], mut sink: impl FnMut(&[u8]) -> bool) -> Result<(), Error> {
        let syn = self.transmit(SYN, &[])?;
        self.seq = syn.ack;
        self.next = syn.seq.wrapping_add(1);
        if request.len() > usize::from(syn.window.min(syn.mss)) {
            return Err(Error::Unsupported);
        }
        self.send(ACK, &[])?;
        let mut first = Some(self.transmit(ACK | PSH, request)?);
        self.seq = self.seq.wrapping_add(request.len() as u32);
        let mut idle = crate::timer::deadline_ms(8000);
        while !idle.expired() {
            let packet = match first.take() {
                Some(p) => p,
                None => match poll()? {
                    Some(p) => p,
                    None => continue,
                },
            };
            if packet.seq != self.next {
                if packet.flags & RST == 0 {
                    self.send(ACK, &[])?;
                }
                continue;
            }
            if packet.flags & RST != 0 {
                return Err(Error::Reset);
            }
            if packet.flags & (ACK | SYN) != ACK || packet.ack != self.seq {
                continue;
            }
            if !packet.data.is_empty() {
                if !sink(&packet.data) {
                    return Err(Error::Sink);
                }
                self.next = self.next.wrapping_add(packet.data.len() as u32);
                idle = crate::timer::deadline_ms(8000);
            }
            if packet.flags & FIN != 0 {
                self.next = self.next.wrapping_add(1);
                self.transmit(FIN | ACK, &[])?;
                return Ok(());
            }
            if !packet.data.is_empty() {
                self.send(ACK, &[])?;
            }
        }
        Err(Error::Timeout)
    }
}

fn poll() -> Result<Option<Packet>, Error> {
    if crate::poll_cancel() {
        return Err(Error::Cancelled);
    }
    super::poll_recv();
    Ok(INBOX.lock().as_mut().and_then(|i| i.packets.pop_front()))
}

pub(super) fn client_active() -> bool { INBOX.lock().is_some() }

pub fn exchange(
    addr: [u8; 4],
    port: u16,
    request: &[u8],
    sink: impl FnMut(&[u8]) -> bool,
) -> Result<(), Error> {
    if super::tcp_server::status().is_some() { return Err(Error::Busy); }
    if request.is_empty() || request.len() > 536 || port == 0 || addr[0] == 0 || addr[0] >= 224 {
        return Err(Error::Unsupported);
    }
    static SERIAL: AtomicU32 = AtomicU32::new(0);
    let nonce = SERIAL.fetch_add(1, Ordering::Relaxed);
    let peer = Peer {
        ip: addr,
        port,
        local: 49152 + (nonce % 16384) as u16,
    };
    {
        let mut slot = INBOX.lock();
        if slot.is_some() {
            return Err(Error::Busy);
        }
        *slot = Some(Inbox {
            peer,
            packets: VecDeque::with_capacity(8),
        });
    }
    let seq = (crate::timer::uptime_ms() as u32)
        .wrapping_mul(250)
        .wrapping_add(nonce.rotate_left(16));
    let mut client = Client { peer, seq, next: 0 };
    let result = client.run(request, sink);
    if result.is_err() && result != Err(Error::Reset) && client.next != 0 {
        let _ = client.send(RST | ACK, &[]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{get_gateway, get_local_ip, TCP_TX};
    static SYN_COUNT: AtomicU32 = AtomicU32::new(0);
    static REQUEST_COUNT: AtomicU32 = AtomicU32::new(0);

    fn simulated_peer(bytes: &[u8]) {
        assert_eq!(checksum(get_local_ip(), get_gateway(), bytes), 0);
        let port = u16::from_be_bytes(bytes[0..2].try_into().unwrap());
        let seq = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let reply = |flags: u8, remote_seq: u32, ack: u32, body: &[u8]| {
            let mut packet = vec![0; 20 + body.len()];
            packet[..2].copy_from_slice(&80u16.to_be_bytes());
            packet[2..4].copy_from_slice(&port.to_be_bytes());
            packet[4..8].copy_from_slice(&remote_seq.to_be_bytes());
            packet[8..12].copy_from_slice(&ack.to_be_bytes());
            packet[12] = 0x50;
            packet[13] = flags;
            packet[14] = 4;
            packet[20..].copy_from_slice(body);
            let sum = checksum(get_gateway(), get_local_ip(), &packet);
            packet[16..18].copy_from_slice(&sum.to_be_bytes());
            receive(get_gateway(), get_local_ip(), &packet);
        };
        let remote = u32::MAX - 1;
        match bytes[13] {
            SYN => {
                if SYN_COUNT.fetch_add(1, Ordering::Relaxed) > 0 {
                    reply(SYN | ACK, remote - 1, seq.wrapping_add(1), &[]);
                }
            }
            flags if flags == ACK | PSH => {
                if REQUEST_COUNT.fetch_add(1, Ordering::Relaxed) > 0 {
                    let ack = seq.wrapping_add((bytes.len() - 20) as u32);
                    reply(ACK, remote, ack, b"abc");
                    reply(ACK, remote, ack, b"abc"); // duplicate
                    reply(ACK, 9, ack, b"later"); // gap
                    reply(ACK | FIN, 1, ack, b"def"); // wrapped sequence number
                }
            }
            flags if flags == ACK | FIN => reply(ACK, 5, seq.wrapping_add(1), &[]),
            _ => {}
        }
    }

    #[test]
    fn retry_loss_and_deliver_in_order_once() {
        let _guard = crate::ARP_TEST.lock().unwrap();
        TCP_TX.with(|cb| cb.set(Some(simulated_peer)));
        let mut received = Vec::new();
        exchange(get_gateway(), 80, b"GET", |data| {
            received.extend_from_slice(data);
            true
        })
        .unwrap();
        TCP_TX.with(|cb| cb.set(None));
        assert_eq!(received, b"abcdef");
        assert_eq!(SYN_COUNT.load(Ordering::Relaxed), 2);
        assert_eq!(REQUEST_COUNT.load(Ordering::Relaxed), 2);
        assert_eq!(
            exchange(get_gateway(), 80, b"GET", |_| true),
            Err(Error::Timeout)
        );
    }
}
