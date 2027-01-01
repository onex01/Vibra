//! Virtio legacy split-ring arithmetic and packet admission, without hardware.
pub const MAX_QUEUE: usize = 1024;
pub const BUFFER: usize = 2048;
pub const HEADER: usize = 10;
pub const MAX_FRAME: usize = 1514;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub count: usize,
    pub avail: usize,
    pub used: usize,
    pub size: usize,
}
impl Layout {
    pub fn new(count: usize) -> Option<Self> {
        if count == 0 || count > MAX_QUEUE || !count.is_power_of_two() {
            return None;
        }
        let avail = 16 * count;
        let used = (avail + 6 + 2 * count + 4095) & !4095;
        Some(Self {
            count,
            avail,
            used,
            size: used + 6 + 8 * count,
        })
    }
    pub fn pending(self, device: u16, consumed: u16) -> Option<usize> {
        let pending = usize::from(device.wrapping_sub(consumed));
        (pending <= self.count).then_some(pending)
    }
    pub fn slot(self, index: u16) -> usize {
        usize::from(index) & (self.count - 1)
    }
}
pub fn rx_length(used: u32, header: &[u8], capacity: usize) -> Option<usize> {
    let used = usize::try_from(used).ok()?;
    // Offload features are declined. Check flags/gso_type before delivering.
    if used < HEADER + 14
        || used > BUFFER
        || header.len() < HEADER
        || header[0] != 0
        || header[1] != 0
    {
        return None;
    }
    let frame = used - HEADER;
    (frame <= MAX_FRAME && frame <= capacity).then_some(frame)
}
pub fn valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layouts_align_used_and_reject_invalid_queue_sizes() {
        for n in [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024] {
            let l = Layout::new(n).unwrap();
            assert_eq!(l.used % 4096, 0);
            assert!(l.used >= l.avail + 6 + 2 * n);
            assert_eq!(l.slot(u16::MAX), n - 1);
        }
        for n in [0, 3, 255, 257, 1025, 2048, usize::MAX] {
            assert_eq!(Layout::new(n), None);
        }
    }
    #[test]
    fn used_index_wrap_and_overrun_are_checked() {
        let l = Layout::new(256).unwrap();
        assert_eq!(l.pending(2, 65534), Some(4));
        assert_eq!(l.pending(0, 65535), Some(1));
        assert_eq!(l.pending(257, 0), None);
        assert_eq!(l.pending(0, 1), None);
    }
    #[test]
    fn rx_bounds_offloads_and_mac_are_checked() {
        let mut h = [0; HEADER];
        assert_eq!(rx_length(24, &h, 14), Some(14));
        for n in [0, 9, 10, 23, 1525, 2048, u32::MAX] {
            assert_eq!(rx_length(n, &h, 2048), None);
        }
        assert_eq!(rx_length(1524, &h, 1514), Some(1514));
        assert_eq!(rx_length(1524, &h, 1513), None);
        h[0] = 1;
        assert_eq!(rx_length(24, &h, 14), None);
        h[0] = 0;
        h[1] = 1;
        assert_eq!(rx_length(24, &h, 14), None);
        assert!(!valid_mac([0; 6]));
        assert!(!valid_mac([255; 6]));
        assert!(valid_mac([2, 0, 0, 0, 0, 1]));
    }
}
