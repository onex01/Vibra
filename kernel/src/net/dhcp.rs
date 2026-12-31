// Foreground DHCPv4 client. Discover/request and explicit lease renewal.
use super::udp::Socket;
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

type Addr = [u8; 4];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub ip: Addr,
    pub mask: Addr,
    pub router: Addr,
    pub dns: Addr,
    pub server: Addr,
    pub seconds: u32,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Busy,
    Timeout,
    Rejected,
    Cancelled,
    Send,
    NoLease,
}

#[derive(Default)]
struct Reply {
    kind: Option<u8>,
    address: Addr,
    server: Option<Addr>,
    mask: Option<Addr>,
    router: Option<Addr>,
    dns: Option<Addr>,
    seconds: Option<u32>,
}

fn unicast(addr: Addr) -> bool {
    !matches!(addr[0], 0 | 127 | 224..=255)
}
fn parse(data: &[u8], xid: u32, mac: [u8; 6]) -> Option<Reply> {
    if data.len() < 241
        || data[..3] != [2, 1, 6]
        || data[4..8] != xid.to_be_bytes()
        || data[28..34] != mac
        || data[236..240] != [99, 130, 83, 99]
    {
        return None;
    }
    let mut r = Reply {
        address: data[16..20].try_into().ok()?,
        ..Reply::default()
    };
    let mut tail = &data[240..];
    loop {
        let (&code, rest) = tail.split_first()?;
        if code == 255 {
            break;
        }
        if code == 0 {
            tail = rest;
            continue;
        }
        let (&len, rest) = rest.split_first()?;
        let value = rest.get(..len as usize)?;
        tail = &rest[len as usize..];
        match code {
            53 if len == 1 && r.kind.is_none() => r.kind = Some(value[0]),
            54 if r.server.is_none() => r.server = Some(value.try_into().ok()?),
            1 if r.mask.is_none() => r.mask = Some(value.try_into().ok()?),
            3 | 6 if len >= 4 && len % 4 == 0 => {
                let field = if code == 3 { &mut r.router } else { &mut r.dns };
                if field.is_some() {
                    return None;
                }
                *field = Some(value[..4].try_into().ok()?);
            }
            51 if r.seconds.is_none() => {
                r.seconds = Some(u32::from_be_bytes(value.try_into().ok()?))
            }
            1 | 3 | 6 | 51 | 52 | 53 | 54 => return None,
            _ => {}
        }
    }
    if !unicast(r.server?) {
        return None;
    }
    Some(r)
}

fn lease(r: &Reply) -> Option<Lease> {
    let l = Lease {
        ip: r.address,
        mask: r.mask?,
        router: r.router?,
        dns: r.dns?,
        server: r.server?,
        seconds: r.seconds?,
    };
    let mask = u32::from_be_bytes(l.mask);
    let ip = u32::from_be_bytes(l.ip);
    let gateway = u32::from_be_bytes(l.router);
    if !(1..=30).contains(&mask.leading_ones())
        || mask.leading_ones() + mask.trailing_zeros() != 32
        || !unicast(l.ip)
        || !unicast(l.dns)
        || !unicast(l.router)
        || ip == gateway
        || l.seconds == 0
        || (ip ^ gateway) & mask != 0
        || [ip, gateway]
            .iter()
            .any(|a| a & !mask == 0 || a & !mask == !mask)
    {
        return None;
    }
    Some(l)
}

#[derive(Clone, Copy)]
enum Phase {
    Discover,
    Request(Addr, Addr),
    Renew(Lease),
}
fn message(xid: u32, mac: [u8; 6], phase: Phase) -> Vec<u8> {
    let mut bytes = vec![0; 240];
    bytes[..3].copy_from_slice(&[1, 1, 6]);
    bytes[4..8].copy_from_slice(&xid.to_be_bytes());
    if let Phase::Renew(l) = phase {
        bytes[12..16].copy_from_slice(&l.ip);
    } else {
        bytes[10] = 0x80;
    }
    bytes[28..34].copy_from_slice(&mac);
    bytes[236..].copy_from_slice(&[99, 130, 83, 99]);
    bytes.extend_from_slice(&[
        53,
        1,
        if matches!(phase, Phase::Discover) {
            1
        } else {
            3
        },
        61,
        7,
        1,
    ]);
    bytes.extend_from_slice(&mac);
    if let Phase::Request(address, server) = phase {
        bytes.extend_from_slice(&[50, 4]);
        bytes.extend_from_slice(&address);
        bytes.extend_from_slice(&[54, 4]);
        bytes.extend_from_slice(&server);
    }
    bytes.extend_from_slice(&[55, 4, 1, 3, 6, 51, 255]);
    bytes.resize(300, 0);
    bytes
}

fn transact(socket: &Socket, mac: [u8; 6], xid: u32, phase: Phase) -> Result<Reply, Error> {
    let bytes = message(xid, mac, phase);
    for delay in [2000, 4000] {
        if crate::poll_cancel() {
            return Err(Error::Cancelled);
        }
        match phase {
            Phase::Renew(l) => socket.send_to(l.server, 67, &bytes),
            _ => socket.send_discovery(&bytes),
        }
        .map_err(|_| Error::Send)?;
        let mut deadline = crate::timer::deadline_ms(delay);
        while !deadline.expired() {
            if crate::poll_cancel() {
                return Err(Error::Cancelled);
            }
            super::poll_recv();
            let Some(msg) = socket.recv() else { continue };
            if msg.port != 67 {
                continue;
            }
            let Some(reply) = parse(&msg.payload, xid, mac) else {
                continue;
            };
            let (ip, server) = match phase {
                Phase::Discover => {
                    if reply.kind == Some(2) && unicast(reply.address) {
                        return Ok(reply);
                    }
                    continue;
                }
                Phase::Request(ip, server) => (ip, server),
                Phase::Renew(l) => (l.ip, l.server),
            };
            if reply.server != Some(server) {
                continue;
            }
            if reply.kind == Some(6) {
                return Err(Error::Rejected);
            }
            if reply.kind == Some(5) && reply.address == ip && lease(&reply).is_some() {
                return Ok(reply);
            }
        }
    }
    Err(Error::Timeout)
}

pub fn request(previous: Option<Lease>) -> Result<Lease, Error> {
    static ID: AtomicU32 = AtomicU32::new(1);
    let xid = ID
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add((crate::timer::uptime_ms() as u32).rotate_left(10));
    let socket = Socket::bind(68).map_err(|_| Error::Busy)?;
    let mac = super::get_local_mac();
    let phase = if let Some(l) = previous {
        Phase::Renew(l)
    } else {
        let offer = transact(&socket, mac, xid, Phase::Discover)?;
        Phase::Request(offer.address, offer.server.ok_or(Error::Rejected)?)
    };
    lease(&transact(&socket, mac, xid, phase)?).ok_or(Error::Rejected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_requires_matching_identity_and_complete_options() {
        let mac = [2, 3, 4, 5, 6, 7];
        let mut p = message(10, mac, Phase::Discover);
        p.truncate(240);
        p[0] = 2;
        p[16..20].copy_from_slice(&[10, 0, 2, 31]);
        p.extend_from_slice(&[
            53, 1, 5, 54, 4, 10, 0, 2, 2, 1, 4, 255, 255, 255, 0, 3, 4, 10, 0, 2, 2, 6, 4, 10, 0,
            2, 3, 51, 4, 0, 0, 0, 60, 255,
        ]);
        for i in 0..p.len() {
            assert!(parse(&p[..i], 10, mac).is_none());
        }
        assert!(parse(&p, 11, mac).is_none());
        assert!(parse(&p, 10, [0; 6]).is_none());
        let mut reply = parse(&p, 10, mac).unwrap();
        let l = lease(&reply).unwrap();
        assert_eq!(l.seconds, 60);
        let renew = message(11, mac, Phase::Renew(l));
        assert_eq!(&renew[12..16], &l.ip);
        reply.mask = Some([255, 0, 255, 0]);
        assert!(lease(&reply).is_none());
        reply.mask = Some([255, 255, 255, 0]);
        reply.router = Some([10, 0, 3, 2]);
        assert!(lease(&reply).is_none());
        p.pop();
        p.extend_from_slice(&[53, 1, 5, 255]);
        assert!(parse(&p, 10, mac).is_none());
    }
}
