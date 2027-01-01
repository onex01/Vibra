// DNS stub resolver over IPv4 UDP (RFC 1035, RFC 3596).
use super::udp::Socket;
use alloc::{vec, vec::Vec};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::sync::atomic::{AtomicU16, Ordering};

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidName,
    Malformed,
    WrongQuestion,
    Truncated,
    Response(u8),
    NoData,
    Timeout,
    Cancelled,
    Transport,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Type {
    A = 1,
    Aaaa = 28,
}

fn query(host: &str, ty: Type, id: u16) -> Result<Vec<u8>, Error> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.len() > 253 {
        return Err(Error::InvalidName);
    }
    let mut q = vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    q[..2].copy_from_slice(&id.to_be_bytes());
    for part in host.split('.') {
        if !(1..=63).contains(&part.len())
            || part.starts_with('-')
            || part.ends_with('-')
            || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Error::InvalidName);
        }
        q.push(part.len() as u8);
        q.extend_from_slice(part.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&(ty as u16).to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    Ok(q)
}

fn word(p: &[u8], i: usize) -> Result<u16, Error> {
    Ok(u16::from_be_bytes(
        p.get(i..i + 2).ok_or(Error::Malformed)?.try_into().unwrap(),
    ))
}

// Compare names in wire format so a literal dot inside a label stays distinct.
fn name(p: &[u8], pos: &mut usize) -> Result<Vec<u8>, Error> {
    let mut at = *pos;
    let mut end = None;
    let mut limit = p.len();
    let mut out = Vec::new();
    loop {
        let n = usize::from(*p.get(at).ok_or(Error::Malformed)?);
        if n >= 192 {
            let target = usize::from(word(p, at)? & 0x3fff);
            if target < 12 || target >= at || at + 2 > limit {
                return Err(Error::Malformed);
            }
            end.get_or_insert(at + 2);
            limit = at;
            at = target;
            continue;
        }
        if n > 63 || out.len() + 1 + n > 255 || at + 1 + n > limit {
            return Err(Error::Malformed);
        }
        out.extend_from_slice(&p[at..at + 1 + n]);
        at += 1 + n;
        if n == 0 {
            *pos = end.unwrap_or(at);
            return Ok(out);
        }
    }
}

fn parse(p: &[u8], q: &[u8], ty: Type) -> Result<Vec<IpAddr>, Error> {
    if p.len() < 12 || p[..2] != q[..2] || word(p, 2)? & 0xf840 != 0x8000 || word(p, 4)? != 1 {
        return Err(Error::WrongQuestion);
    }
    let mut pos = 12;
    let mut wanted = name(p, &mut pos)?;
    if !wanted.eq_ignore_ascii_case(&q[12..q.len() - 4])
        || p.get(pos..pos + 4) != Some(&q[q.len() - 4..])
    {
        return Err(Error::WrongQuestion);
    }
    if p[2] & 2 != 0 || p.len() > 512 {
        return Err(Error::Truncated);
    }
    if p[3] & 15 != 0 {
        return Err(Error::Response(p[3] & 15));
    }
    pos += 4;
    let mut aliases = Vec::new();
    let mut addresses = Vec::new();
    for section in [6, 8, 10] {
        for _ in 0..word(p, section)? {
            let owner = name(p, &mut pos)?;
            let kind = word(p, pos)?;
            let class = word(p, pos + 2)?;
            let len = usize::from(word(p, pos + 8)?);
            pos += 10;
            let bytes = p.get(pos..pos + len).ok_or(Error::Malformed)?;
            if section == 6 && class == 1 {
                if kind == 5 {
                    let mut next = pos;
                    let alias = name(p, &mut next)?;
                    if next != pos + len {
                        return Err(Error::Malformed);
                    }
                    aliases.push((owner, alias));
                } else if kind == ty as u16 {
                    let addr = match ty {
                        Type::A => IpAddr::V4(Ipv4Addr::from(
                            <[u8; 4]>::try_from(bytes).map_err(|_| Error::Malformed)?,
                        )),
                        Type::Aaaa => IpAddr::V6(Ipv6Addr::from(
                            <[u8; 16]>::try_from(bytes).map_err(|_| Error::Malformed)?,
                        )),
                    };
                    addresses.push((owner, addr));
                }
            }
            pos += len;
        }
    }
    if pos != p.len() {
        return Err(Error::Malformed);
    }
    for _ in 0..=aliases.len() {
        let mut matches = aliases
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(&wanted));
        let result: Vec<_> = addresses
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(&wanted))
            .map(|(_, ip)| *ip)
            .collect();
        let Some((_, next)) = matches.next() else {
            return if result.is_empty() {
                Err(Error::NoData)
            } else {
                Ok(result)
            };
        };
        if matches.next().is_some() || !result.is_empty() {
            return Err(Error::Malformed);
        }
        wanted = next.clone();
    }
    Err(Error::Malformed)
}

pub fn resolve(host: &str, ty: Type, server: Ipv4Addr, port: u16) -> Result<Vec<IpAddr>, Error> {
    static SERIAL: AtomicU16 = AtomicU16::new(0);
    let id = SERIAL
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(crate::timer::uptime_ms() as u16);
    let q = query(host, ty, id)?;
    let socket = Socket::bind(49153 + id % 16383).map_err(|_| Error::Transport)?;
    for _ in 0..2 {
        socket
            .send_to(server.octets(), port, &q)
            .map_err(|_| Error::Transport)?;
        let mut deadline = crate::timer::deadline_ms(2000);
        while !deadline.expired() {
            if crate::poll_cancel() {
                return Err(Error::Cancelled);
            }
            super::poll_recv();
            if let Some(msg) = socket.recv() {
                if msg.source == server.octets() && msg.port == port {
                    match parse(&msg.payload, &q, ty) {
                        Err(Error::WrongQuestion | Error::Malformed) => continue,
                        answer => return answer,
                    }
                }
            }
        }
    }
    Err(Error::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_question_and_compression() {
        let q = query("Ab.test.", Type::A, 123).unwrap();
        let mut p = q.clone();
        p[2] = 0x81;
        p[7] = 2;
        p.extend_from_slice(&[192, 12, 0, 5, 0, 1, 0, 0, 0, 1, 0, 4, 1, b'x', 192, 15]);
        p.extend_from_slice(&[192, 37, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 1, 2, 3, 4]);
        assert_eq!(parse(&p, &q, Type::A), Ok(vec![IpAddr::from([1, 2, 3, 4])]));
        for i in 0..p.len() {
            assert!(parse(&p[..i], &q, Type::A).is_err());
        }
        p[42] = 41;
        assert_eq!(parse(&p, &q, Type::A), Err(Error::Malformed));
        p[42] = 15;
        assert_eq!(parse(&p, &q, Type::A), Err(Error::NoData));
        p[13] = b'z';
        assert_eq!(parse(&p, &q, Type::A), Err(Error::WrongQuestion));
    }
    #[test]
    fn reject_bad_names_and_negative_answers() {
        for s in [
            "",
            ".",
            "a..b",
            "-a",
            "b-",
            "x/a",
            &"a".repeat(64),
            &"x.".repeat(128),
        ] {
            assert_eq!(query(s, Type::A, 0), Err(Error::InvalidName));
        }
        let q = query("x.test", Type::Aaaa, 0).unwrap();
        let mut p = q.clone();
        p[2] = 0x83;
        assert_eq!(parse(&p, &q, Type::Aaaa), Err(Error::Truncated));
        p[2] = 0x81;
        p[3] = 3;
        assert_eq!(parse(&p, &q, Type::Aaaa), Err(Error::Response(3)));
        p[3] = 0;
        p[7] = 1;
        p.extend_from_slice(&[192, 12, 0, 28, 0, 1, 0, 0, 0, 1, 0, 16]);
        p.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        assert_eq!(
            parse(&p, &q, Type::Aaaa),
            Ok(vec![IpAddr::V6(Ipv6Addr::LOCALHOST)])
        );
    }
}

pub static SERVER: spin::Mutex<Ipv4Addr> = spin::Mutex::new(Ipv4Addr::new(10, 0, 2, 3));

pub fn server() -> Ipv4Addr {
    *SERVER.lock()
}
