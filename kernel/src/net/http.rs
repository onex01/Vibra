// Strict HTTP/1.0 GET subset with known length, no redirects or transfer coding.
use super::{dns, tcp};
use alloc::{format, vec::Vec};
use core::net::{IpAddr, Ipv4Addr};

const MAX_HEADER: usize = 8192;
const MAX_BODY: usize = 8 * 1024 * 1024;
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Url,
    Dns(dns::Error),
    Tcp(tcp::Error),
    Header,
    Status,
    Length,
    Encoding,
    Write,
}

fn length(bytes: &[u8]) -> Result<usize, Error> {
    let header = core::str::from_utf8(bytes).map_err(|_| Error::Header)?;
    let mut lines = header.split("\r\n");
    let mut status = lines.next().ok_or(Error::Header)?.split(' ');
    if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) || status.next() != Some("200") {
        return Err(Error::Status);
    }
    let mut size = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(Error::Header)?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return Err(Error::Header);
        }
        let value = value.trim_matches([' ', '\t']);
        if key.eq_ignore_ascii_case("Content-Length") {
            if size.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::Length);
            }
            size = Some(
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= MAX_BODY)
                    .ok_or(Error::Length)?,
            );
        }
        if key.eq_ignore_ascii_case("Transfer-Encoding")
            || (key.eq_ignore_ascii_case("Content-Encoding")
                && !value.eq_ignore_ascii_case("identity"))
        {
            return Err(Error::Encoding);
        }
    }
    size.ok_or(Error::Length)
}

#[derive(Default)]
struct Response {
    header: Vec<u8>,
    expected: Option<usize>,
    count: usize,
}
impl Response {
    fn push(
        &mut self,
        mut bytes: &[u8],
        write: &mut impl FnMut(&[u8]) -> bool,
    ) -> Result<(), Error> {
        while self.expected.is_none() {
            let Some((&b, rest)) = bytes.split_first() else {
                return Ok(());
            };
            if self.header.len() >= MAX_HEADER {
                return Err(Error::Header);
            }
            self.header.push(b);
            bytes = rest;
            if self.header.ends_with(b"\r\n\r\n") {
                self.expected = Some(length(&self.header[..self.header.len() - 4])?);
            }
        }
        if bytes.len() > self.expected.unwrap() - self.count {
            return Err(Error::Length);
        }
        if !bytes.is_empty() && !write(bytes) {
            return Err(Error::Write);
        }
        self.count += bytes.len();
        Ok(())
    }
    fn finish(self) -> Result<usize, Error> {
        if self.expected == Some(self.count) {
            Ok(self.count)
        } else {
            Err(Error::Length)
        }
    }
}

pub fn get(url: &str, mut write: impl FnMut(&[u8]) -> bool) -> Result<usize, Error> {
    if url.len() > 450
        || !url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
    {
        return Err(Error::Url);
    }
    let url = url.strip_prefix("http://").ok_or(Error::Url)?;
    let (authority, path) = url.split_once('/').unwrap_or((url, ""));
    let (host, port) = match authority.split_once(':') {
        None => (authority, 80),
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or(Error::Url)?,
        ),
    };
    let ip = match host.parse::<Ipv4Addr>() {
        Ok(ip) => ip,
        Err(_) if host.bytes().all(|b| b == b'.' || b.is_ascii_digit()) => return Err(Error::Url),
        Err(_) => match dns::resolve(host, dns::Type::A, dns::server(), 53)
            .map_err(Error::Dns)?
            .first()
        {
            Some(IpAddr::V4(ip)) => *ip,
            _ => return Err(Error::Dns(dns::Error::NoData)),
        },
    };
    let request = format!("GET /{path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    let mut response = Response::default();
    let mut error = None;
    let result = tcp::exchange(ip.octets(), port, request.as_bytes(), |chunk| {
        error = response.push(chunk, &mut write).err();
        error.is_none()
    });
    if let Some(e) = error {
        return Err(e);
    }
    result.map_err(Error::Tcp)?;
    response.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_header_boundary_and_binary_body() {
        let raw = b"HTTP/1.0 200 OK\r\ncontent-length: 3\r\n\r\n\x00a\xff";
        for cut in 0..=raw.len() {
            let mut r = Response::default();
            let mut data = Vec::new();
            for chunk in [&raw[..cut], &raw[cut..]] {
                r.push(chunk, &mut |b| {
                    data.extend_from_slice(b);
                    true
                })
                .unwrap();
            }
            assert_eq!(r.finish(), Ok(3));
            assert_eq!(data, b"\x00a\xff");
        }
    }
    #[test]
    fn reject_ambiguous_incomplete_or_unsupported_responses() {
        for header in [
            "HTTP/1.0 404 no\r\nContent-Length: 0",
            "HTTP/1.1 200 OK",
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 1",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 1",
            "HTTP/1.0 200 OK\r\nContent-Length: 999999999999",
        ] {
            assert!(length(header.as_bytes()).is_err());
        }
        for body in [b"a".as_slice(), b"abc"] {
            let mut r = Response::default();
            r.push(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n", &mut |_| {
                true
            })
            .unwrap();
            assert!(r
                .push(body, &mut |_| true)
                .and_then(|_| r.finish())
                .is_err());
        }
        for url in [
            "https://example.test/",
            "http://127.0.0.1/\r\n",
            "http://1.2.3/",
            "http://1.2.3.4:0/",
        ] {
            assert_eq!(get(url, |_| true), Err(Error::Url));
        }
    }
}
