use super::ip;
use alloc::{collections::VecDeque, vec::Vec};
use spin::Mutex;

const MAX_PAYLOAD: usize = 1472;
const MAX_PORTS: usize = 16;
const QUEUE_DEPTH: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidPort,
    InUse,
    Full,
    TooLarge,
    NoRoute,
}

#[derive(Debug)]
pub struct Datagram {
    pub source: [u8; 4],
    pub port: u16,
    pub payload: Vec<u8>,
}
struct Binding {
    port: u16,
    queue: VecDeque<Datagram>,
}
static PORTS: Mutex<Vec<Binding>> = Mutex::new(Vec::new());
pub struct Socket {
    port: u16,
}

impl Socket {
    pub fn bind(port: u16) -> Result<Self, Error> {
        if port == 0 {
            return Err(Error::InvalidPort);
        }
        let mut ports = PORTS.lock();
        if ports.iter().any(|b| b.port == port) {
            return Err(Error::InUse);
        }
        if ports.len() == MAX_PORTS {
            return Err(Error::Full);
        }
        ports.push(Binding {
            port,
            queue: VecDeque::with_capacity(QUEUE_DEPTH),
        });
        Ok(Self { port })
    }

    pub fn recv(&self) -> Option<Datagram> {
        PORTS
            .lock()
            .iter_mut()
            .find(|b| b.port == self.port)?
            .queue
            .pop_front()
    }

    pub fn send_to(&self, addr: [u8; 4], port: u16, bytes: &[u8]) -> Result<(), Error> {
        let src = super::get_local_ip();
        if src == [0; 4] {
            return Err(Error::NoRoute);
        }
        self.send(src, addr, port, bytes)
    }

    /// A cache miss submits ARP and returns NoRoute immediately.
    pub fn send_to_nonblocking(&self, addr: [u8; 4], port: u16, bytes: &[u8]) -> Result<(), Error> {
        let src = super::get_local_ip();
        if src == [0; 4] { return Err(Error::NoRoute); }
        self.send_mode(src, addr, port, bytes, false)
    }

    pub(super) fn send_discovery(&self, bytes: &[u8]) -> Result<(), Error> {
        if self.port != 68 {
            return Err(Error::InvalidPort);
        }
        self.send([0; 4], [255; 4], 67, bytes)
    }

    fn send(&self, src: [u8; 4], addr: [u8; 4], port: u16, bytes: &[u8]) -> Result<(), Error> {
        self.send_mode(src, addr, port, bytes, true)
    }

    fn send_mode(&self, src: [u8; 4], addr: [u8; 4], port: u16, bytes: &[u8], wait: bool) -> Result<(), Error> {
        if port == 0 {
            return Err(Error::InvalidPort);
        }
        if bytes.len() > MAX_PAYLOAD {
            return Err(Error::TooLarge);
        }
        let mut packet = alloc::vec![0; 8 + bytes.len()];
        packet[..2].copy_from_slice(&self.port.to_be_bytes());
        packet[2..4].copy_from_slice(&port.to_be_bytes());
        packet[4..6].copy_from_slice(&((8 + bytes.len()) as u16).to_be_bytes());
        packet[8..].copy_from_slice(bytes);
        let sum = checksum(src, addr, &packet);
        packet[6..8].copy_from_slice(&if sum == 0 { u16::MAX } else { sum }.to_be_bytes());
        let sent = if wait { ip::send_from(src, addr, ip::IP_PROTO_UDP, &packet) }
            else { ip::send_from_nonblocking(src, addr, ip::IP_PROTO_UDP, &packet) };
        sent.then_some(())
            .ok_or(Error::NoRoute)
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        PORTS.lock().retain(|b| b.port != self.port);
    }
}
fn checksum(src: [u8; 4], dst: [u8; 4], data: &[u8]) -> u16 {
    let mut pseudo = [0; 12];
    pseudo[..4].copy_from_slice(&src);
    pseudo[4..8].copy_from_slice(&dst);
    pseudo[9] = ip::IP_PROTO_UDP;
    pseudo[10..].copy_from_slice(&(data.len() as u16).to_be_bytes());
    let sum = u32::from(!ip::internet_checksum(&pseudo)) + u32::from(!ip::internet_checksum(data));
    !((sum & 0xffff) + (sum >> 16)) as u16
}
pub(super) fn receive(src: [u8; 4], dst: [u8; 4], data: &[u8]) {
    if !(8..=8 + MAX_PAYLOAD).contains(&data.len())
        || usize::from(u16::from_be_bytes([data[4], data[5]])) != data.len()
        || (data[6..8] != [0, 0] && checksum(src, dst, data) != 0)
    {
        return;
    }
    let port = u16::from_be_bytes([data[2], data[3]]);
    let mut ports = PORTS.lock();
    if let Some(binding) = ports.iter_mut().find(|b| b.port == port) {
        if binding.queue.len() < QUEUE_DEPTH {
            binding.queue.push_back(Datagram {
                source: src,
                port: u16::from_be_bytes([data[0], data[1]]),
                payload: data[8..].to_vec(),
            });
        }
    }
}
