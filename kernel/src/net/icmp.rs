// ICMPv4 echo for one foreground ping at a time.
use super::ip::{internet_checksum, send_ip, IP_PROTO_ICMP};
use core::sync::atomic::{AtomicU16, Ordering};
use spin::Mutex;

struct Probe {
    target: [u8; 4],
    id: u16,
    seq: u16,
    data: [u8; 64],
    answered: bool,
}
static PENDING: Mutex<Option<Probe>> = Mutex::new(None);

fn echo(kind: u8, id: u16, seq: u16, payload: &[u8]) -> alloc::vec::Vec<u8> {
    let mut bytes = alloc::vec![0; 8 + payload.len()];
    bytes[0] = kind;
    bytes[4..6].copy_from_slice(&id.to_be_bytes());
    bytes[6..8].copy_from_slice(&seq.to_be_bytes());
    bytes[8..].copy_from_slice(payload);
    let sum = internet_checksum(&bytes);
    bytes[2..4].copy_from_slice(&sum.to_be_bytes());
    bytes
}

pub fn handle_icmp(src: [u8; 4], dst: [u8; 4], data: &[u8]) {
    if dst != super::get_local_ip()
        || src[0] == 0
        || src[0] >= 224
        || !(8..=1480).contains(&data.len())
        || data[1] != 0
        || internet_checksum(data) != 0
    {
        return;
    }
    let id = u16::from_be_bytes([data[4], data[5]]);
    let seq = u16::from_be_bytes([data[6], data[7]]);
    match data[0] {
        8 => {
            // Receive polling also runs while the line editor owns input.
            // An unlearned sender must not make that path wait for ARP.
            super::ip::send_from_nonblocking(dst, src, IP_PROTO_ICMP,
                &echo(0, id, seq, &data[8..]));
        }
        0 => {
            if let Some(probe) = PENDING.lock().as_mut() {
                if (probe.target, probe.id, probe.seq) == (src, id, seq) && data[8..] == probe.data
                {
                    probe.answered = true;
                }
            }
        }
        _ => {}
    }
}

pub fn probe(target: [u8; 4], seq: u16) -> Option<u64> {
    static ID: AtomicU16 = AtomicU16::new(1);
    let id = ID.fetch_add(1, Ordering::Relaxed);
    let start = crate::timer::uptime_ms();
    let mut data = [0; 64];
    data[..8].copy_from_slice(&start.to_be_bytes());
    {
        let mut pending = PENDING.lock();
        if pending.is_some() {
            return None;
        }
        *pending = Some(Probe {
            target,
            id,
            seq,
            data,
            answered: false,
        });
    }
    if send_ip(target, IP_PROTO_ICMP, &echo(8, id, seq, &data)) {
        let mut deadline = crate::timer::deadline_ms(2000);
        while !deadline.expired() && !crate::poll_cancel() {
            super::poll_recv();
            if PENDING.lock().as_ref().is_some_and(|p| p.answered) {
                break;
            }
        }
    }
    let response = PENDING.lock().take()?;
    response
        .answered
        .then(|| crate::timer::uptime_ms().wrapping_sub(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reply_matches_source_checksum_sequence_and_payload() {
        let target = [10, 0, 2, 2];
        let local = super::super::get_local_ip();
        *PENDING.lock() = Some(Probe {
            target,
            id: 2,
            seq: 3,
            data: [5; 64],
            answered: false,
        });
        let mut reply = echo(0, 2, 3, &[5; 64]);
        handle_icmp([10, 0, 2, 3], local, &reply);
        handle_icmp(target, [255; 4], &reply);
        handle_icmp(target, local, &echo(0, 2, 4, &[5; 64]));
        handle_icmp(target, local, &echo(0, 2, 3, &[6; 64]));
        reply[2] ^= 1;
        handle_icmp(target, local, &reply);
        assert!(!PENDING.lock().as_ref().unwrap().answered);
        reply[2] ^= 1;
        handle_icmp(target, local, &reply);
        assert!(PENDING.lock().take().unwrap().answered);
    }
}
