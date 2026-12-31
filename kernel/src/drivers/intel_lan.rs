//! Admission rules for a single, firmware-configured Intel LAN port.
pub const LEGACY: u16 = 0x100e;
pub const PCIE: u16 = 0x10d3;
pub const PCH: u16 = 0x15a3;

pub fn name(id: u16) -> Option<&'static str> {
    match id {
        LEGACY => Some("82540EM"),
        PCIE => Some("82574L"),
        PCH => Some("I218-V"),
        _ => None,
    }
}

pub fn link(status: u32) -> &'static str {
    if status == u32::MAX {
        return "unavailable";
    }
    if status & 2 == 0 {
        return "down";
    }
    match ((status >> 6) & 3, status & 1) {
        (0, 0) => "10 half",
        (0, _) => "10 full",
        (1, 0) => "100 half",
        (1, _) => "100 full",
        (_, 0) => "1000 half",
        (_, _) => "1000 full",
    }
}

pub fn station(low: u32, high: u32) -> Result<[u8; 6], &'static str> {
    let [a, b, c, d] = low.to_le_bytes();
    let [e, f, _, _] = high.to_le_bytes();
    let mac = [a, b, c, d, e, f];
    if high & (1 << 31) == 0 || mac == [0; 6] || a & 1 != 0 {
        return Err("invalid RAR0 station address");
    }
    Ok(mac)
}

#[derive(Default)]
pub struct State {
    pub ctrl: u32,
    pub status: u32,
    pub ext: u32,
    pub fwsm: u32,
    pub rx: u32,
    pub tx: u32,
    pub rx1_len: u32,
    pub tx1_len: u32,
}

impl State {
    pub fn check(&self) -> Result<(), &'static str> {
        if self.status == u32::MAX || self.ctrl == u32::MAX {
            return Err("MMIO unavailable");
        }
        if self.ctrl & ((1 << 26) | (1 << 31)) != 0 {
            return Err("controller in reset");
        }
        if self.ext & (1 << 28) != 0 || self.fwsm & 0xe != 0 {
            return Err("firmware or driver ownership");
        }
        if (self.rx | self.tx) & 2 != 0 {
            return Err("RX/TX already active");
        }
        if self.rx1_len != 0 || self.tx1_len != 0 {
            return Err("queue 1 configured");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_unsafe_handoff() {
        assert!(State::default().check().is_ok());
        for bad in [
            State {
                ctrl: 1 << 26,
                ..Default::default()
            },
            State {
                status: u32::MAX,
                ..Default::default()
            },
            State {
                ext: 1 << 28,
                ..Default::default()
            },
            State {
                fwsm: 6,
                ..Default::default()
            },
            State {
                rx: 2,
                ..Default::default()
            },
            State {
                tx: 2,
                ..Default::default()
            },
            State {
                tx1_len: 128,
                ..Default::default()
            },
            State {
                rx1_len: 128,
                ..Default::default()
            },
        ] {
            assert!(bad.check().is_err());
        }
    }
    #[test]
    fn link_and_station() {
        assert_eq!(link(0x83), "1000 full");
        assert_eq!(link(0x42), "100 half");
        assert_eq!(link(0x81), "down");
        assert_eq!(link(u32::MAX), "unavailable");
        assert_eq!(
            station(0x44332202, 0x80006655),
            Ok([2, 0x22, 0x33, 0x44, 0x55, 0x66])
        );
        assert!(station(2, 0).is_err());
        assert!(station(0, 1 << 31).is_err());
        assert!(station(1, 1 << 31).is_err());
    }
}
