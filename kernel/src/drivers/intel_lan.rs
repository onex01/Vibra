//! Admission rules for a single, firmware-configured Intel LAN port.
pub const LEGACY: u16 = 0x100e;
pub const PCIE: u16 = 0x10d3;
pub const PCH: u16 = 0x15a3;

/// Check the final host enable state after DMA publication. Callers must
/// retain published rings even when this validation fails.
pub fn host_ready(command: u16, ctrl: u32, status: u32, rx: u32, tx: u32) -> bool {
    command != u16::MAX
        && command & 6 == 6
        && [ctrl, status, rx, tx]
            .iter()
            .all(|value| *value != u32::MAX)
        && ctrl & ((1 << 26) | (1 << 31) | 4) == 0
        && rx & 2 != 0
        && tx & 2 != 0
}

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

/// Descriptor byte count includes FCS when RCTL.SECRC is clear. The
/// hardware CRC error bit is checked separately by the RX descriptor path.
pub fn received_frame_len(reported: usize, includes_fcs: bool, capacity: usize) -> Option<usize> {
    let len = reported.checked_sub(if includes_fcs { 4 } else { 0 })?;
    ((14..=1514).contains(&len) && len <= capacity).then_some(len)
}

#[derive(Clone, Copy, Default)]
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
    pub fn driver_loaded(&self) -> bool {
        self.ext & (1 << 28) != 0
    }

    pub fn firmware_valid(&self) -> bool {
        self.fwsm & 0x8000 != 0
    }

    pub fn firmware_mode(&self) -> u32 {
        (self.fwsm & 0xe) >> 1
    }

    pub fn phy_reset_allowed(&self) -> bool {
        self.fwsm & 0x40 != 0
    }

    pub fn check_pch_reuse(&self) -> Result<(), &'static str> {
        // Firmware management and DRV_LOAD are compatible with host queues.
        // This entry point is restricted to I218-V by the caller. It keeps
        // PHY/NVM/ME state, requires a firmware-established link, and still
        // rejects reset, active queues and a configured second queue.
        let idle = Self {
            ext: 0,
            fwsm: 0,
            ..*self
        };
        idle.check()?;
        if self.status & 2 == 0 {
            return Err("I218-V firmware link down");
        }
        Ok(())
    }

    pub fn check(&self) -> Result<(), &'static str> {
        if self.status == u32::MAX || self.ctrl == u32::MAX {
            return Err("MMIO unavailable");
        }
        if self.ctrl & ((1 << 26) | (1 << 31)) != 0 {
            return Err("controller in reset");
        }
        // DRV_LOAD is a software notification, not a hardware semaphore.
        // A firmware management mode also does not exclude a host driver.
        // Generic 82574L admission remains conservative. I218-V uses
        // check_pch_reuse and the bounded host-register transition.
        match (self.driver_loaded(), self.firmware_mode() != 0) {
            (true, true) => {
                return Err("driver-loaded flag set and firmware management mode active")
            }
            (true, false) => return Err("driver-loaded flag set"),
            (false, true) => return Err("firmware management mode active"),
            (false, false) => {}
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

/// I218-V host-queue reuse without MAC/PHY reset or shared ME-filter writes.
/// Constants follow Linux e1000e defines.h, regs.h and ich8lan.h. The
/// register algorithm is shared by the hardware adapter and trace tests.
pub mod pch_reuse {
    use super::State;

    pub const CTRL: u64 = 0;
    pub const STATUS: u64 = 8;
    pub const CTRL_EXT: u64 = 0x18;
    pub const IMS: u64 = 0xd0;
    pub const IMC: u64 = 0xd8;
    pub const RCTL: u64 = 0x100;
    pub const TCTL: u64 = 0x400;
    pub const TIPG: u64 = 0x410;
    pub const RXDCTL: u64 = 0x2828;
    pub const TXDCTL0: u64 = 0x3828;
    pub const TXDCTL1: u64 = 0x3928;
    pub const RFCTL: u64 = 0x5008;
    pub const MRQC: u64 = 0x5818;
    pub const FWSM: u64 = 0x5b54;
    const GIO_DISABLE: u32 = 4;
    const MASTER_ENABLED: u32 = 1 << 19;
    const ENABLE: u32 = 2;
    const SECRC: u32 = 1 << 26;
    const THRESHOLDS: u32 = 0x003f_3f3f;
    const GRAN: u32 = 1 << 24;
    const COUNT_DESC: u32 = 1 << 22;
    const TCTL_FIELDS: u32 = 0x003f_fff0;

    pub trait Io {
        fn read(&mut self, offset: u64) -> u32;
        fn write(&mut self, offset: u64, value: u32);
        /// Must use a bounded monotonic deadline and stopped-clock fallback.
        fn wait(&mut self) -> Result<(), &'static str>;
    }

    #[derive(Clone, Copy)]
    struct Update {
        offset: u64,
        old: u32,
        new: u32,
        mask: u32,
    }

    impl Update {
        fn read(io: &mut impl Io, offset: u64, mask: u32, bits: u32) -> Self {
            let old = io.read(offset);
            Self {
                offset,
                old,
                new: (old & !mask) | bits,
                mask: mask | bits,
            }
        }
    }

    pub struct Prepared {
        ctrl: u32,
        ims: u32,
        updates: [Update; 9],
        pub rx_includes_fcs: bool,
    }

    fn state(io: &mut impl Io) -> State {
        State {
            ctrl: io.read(CTRL),
            status: io.read(STATUS),
            ext: io.read(CTRL_EXT),
            fwsm: io.read(FWSM),
            rx: io.read(RCTL),
            tx: io.read(TCTL),
            rx1_len: io.read(0x2908),
            tx1_len: io.read(0x3908),
        }
    }

    impl Prepared {
        fn rollback(&self, io: &mut impl Io, applied: usize) {
            // Only the successfully reached host configuration prefix can
            // have changed. DMA addresses have not been exposed yet.
            for update in self.updates[..applied].iter().rev() {
                let current = io.read(update.offset);
                io.write(
                    update.offset,
                    (current & !update.mask) | (update.old & update.mask),
                );
            }
            let ctrl = io.read(CTRL);
            io.write(CTRL, (ctrl & !GIO_DISABLE) | (self.ctrl & GIO_DISABLE));
            io.write(IMC, u32::MAX);
            io.write(IMS, self.ims);
        }

        /// Call only after publishing both fully initialized DMA rings and
        /// enabling PCI memory/bus mastering. No rollback is safe afterwards.
        pub fn enable_after_publish(self, io: &mut impl Io) {
            let ctrl = io.read(CTRL);
            io.write(CTRL, (ctrl & !GIO_DISABLE) | (1 << 6));
            io.write(TCTL, self.updates[7].new | ENABLE);
            io.write(RCTL, self.updates[8].new | ENABLE);
        }
    }

    pub fn prepare(io: &mut impl Io) -> Result<Prepared, &'static str> {
        let initial = state(io);
        initial.check_pch_reuse()?;
        let mut plan = Prepared {
            ctrl: initial.ctrl,
            ims: io.read(IMS),
            updates: [
                // DRV_LOAD is an idempotent notification. RO_DIS preserves
                // Linux's ordering requirement without resetting the PHY.
                Update::read(io, CTRL_EXT, 0, (1 << 28) | (1 << 17)),
                // Disable RSS steering. Keep protocol-field selections.
                Update::read(io, MRQC, 7, 0),
                // Legacy descriptors and the Linux NFS-filter workaround.
                Update::read(io, RFCTL, 1 << 15, 0xc0),
                // Preserve reserved/workaround bits and set COUNT_DESC as
                // Linux PCH initialization does. Queue thresholds match.
                Update::read(io, TXDCTL0, THRESHOLDS | GRAN | COUNT_DESC, 0x0141_011f),
                Update::read(io, TXDCTL1, THRESHOLDS | GRAN | COUNT_DESC, 0x0141_011f),
                Update::read(io, RXDCTL, THRESHOLDS | GRAN, 0x0101_011f),
                Update::read(io, TIPG, 0x3fff_ffff, 8 | (8 << 10) | (6 << 20)),
                // Linux collision threshold 15 and distance 63. Preserve
                // MULR and all bits outside the host collision fields.
                Update::read(
                    io,
                    TCTL,
                    TCTL_FIELDS | ENABLE,
                    8 | (15 << 4) | (63 << 12) | (1 << 24),
                ),
                // Legacy 2048-byte RX, broadcast enabled. Preserve SECRC
                // because stripping also changes SMBUS management frames.
                Update {
                    offset: RCTL,
                    old: initial.rx,
                    new: (initial.rx & SECRC) | (1 << 15),
                    mask: !SECRC,
                },
            ],
            rx_includes_fcs: initial.rx & SECRC == 0,
        };
        io.write(IMC, u32::MAX);
        io.write(CTRL, initial.ctrl | GIO_DISABLE);
        let mut applied = 0;
        let result = (|| {
            if io.read(CTRL) & GIO_DISABLE == 0 {
                return Err("I218-V PCIe master disable not acknowledged");
            }
            while io.read(STATUS) & MASTER_ENABLED != 0 {
                io.wait()?;
            }
            // Catch a firmware queue transition or disappearing link while
            // DMA allocations and PCIe drain were in progress.
            state(io).check_pch_reuse()?;
            for update in &mut plan.updates {
                // Preserve hardware/firmware bits outside the host fields,
                // including any change since the initial snapshot.
                let current = io.read(update.offset);
                if current == u32::MAX {
                    return Err("I218-V MMIO unavailable during configuration");
                }
                update.old = current;
                update.new = (current & !update.mask) | (update.new & update.mask);
                // Include the failed write in rollback in case hardware
                // accepted only a subset of its writable fields.
                applied += 1;
                io.write(update.offset, update.new);
                let observed = io.read(update.offset);
                if observed == u32::MAX || observed & update.mask != update.new & update.mask {
                    return Err("I218-V host configuration write rejected");
                }
            }
            plan.rx_includes_fcs = plan.updates[8].new & SECRC == 0;
            // Firmware must not start an old queue before ring publication.
            state(io).check_pch_reuse()
        })();
        if let Err(error) = result {
            plan.rollback(io, applied);
            return Err(error);
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::pch_reuse::{self as pch, Io};
    use super::*;
    use std::{collections::BTreeMap, vec::Vec};

    struct Mock {
        regs: BTreeMap<u64, u32>,
        trace: Vec<(char, u64, u32)>,
        waits: usize,
        drain_after: Option<usize>,
        reject: Option<u64>,
        race_rx: bool,
        lose_link: bool,
        reject_disable: bool,
        crc_after_drain: Option<bool>,
        unrelated_change_on_reject: bool,
    }

    impl Mock {
        fn t450() -> Self {
            Self {
                regs: BTreeMap::from([
                    (pch::CTRL, 0x0018_0240),
                    (pch::STATUS, 0x0008_0043),
                    (pch::CTRL_EXT, 0x115a_1006),
                    (pch::FWSM, 0xe001_c25c),
                    (pch::RCTL, 0),
                    (pch::TCTL, 0x3003_f0f8),
                    (pch::IMS, 0x480),
                    (pch::RFCTL, 0x0005_8023),
                    (pch::MRQC, 0x00ff_0001),
                    (pch::TXDCTL0, 0xa044_aa0b),
                    (pch::TXDCTL1, 0x8044_bb04),
                    (pch::RXDCTL, 0x8044_cc02),
                    (pch::TIPG, 0xc060_2008),
                    (0x5820, 0x1234_5678), // ME management control
                    (0x5860, 0x8765_4321), // ME-to-host filtering
                    (0xf00, 0x0000_0040),  // shared configuration
                    (0x5400, 0x4433_2202),
                    (0x5404, 0x8000_6655),
                ]),
                trace: Vec::new(),
                waits: 0,
                drain_after: Some(2),
                reject: None,
                race_rx: false,
                lose_link: false,
                reject_disable: false,
                crc_after_drain: None,
                unrelated_change_on_reject: false,
            }
        }

        fn register(&self, offset: u64) -> u32 {
            self.regs.get(&offset).copied().unwrap_or(0)
        }
    }

    impl Io for Mock {
        fn read(&mut self, offset: u64) -> u32 {
            if offset == pch::STATUS
                && self.register(pch::CTRL) & 4 != 0
                && self.drain_after.is_some_and(|n| self.waits >= n)
            {
                *self.regs.get_mut(&pch::STATUS).unwrap() &= !(1 << 19);
                if self.race_rx {
                    self.regs.insert(pch::RCTL, 2);
                }
                if self.lose_link {
                    *self.regs.get_mut(&pch::STATUS).unwrap() &= !2;
                }
                if let Some(strip) = self.crc_after_drain {
                    let rx = self.register(pch::RCTL) & !(1 << 26);
                    self.regs
                        .insert(pch::RCTL, rx | if strip { 1 << 26 } else { 0 });
                }
            }
            let value = self.register(offset);
            self.trace.push(('R', offset, value));
            value
        }

        fn write(&mut self, offset: u64, value: u32) {
            self.trace.push(('W', offset, value));
            if self.reject == Some(offset) {
                self.reject = None;
                if self.unrelated_change_on_reject {
                    // Synthetic changes outside the host-controlled fields.
                    // Host DMA drain does not globally freeze management.
                    self.regs
                        .insert(pch::CTRL_EXT, self.register(pch::CTRL_EXT) | 0x80);
                    self.regs.insert(pch::CTRL, self.register(pch::CTRL) | 0x20);
                }
                return;
            }
            if offset == pch::CTRL && value & 4 != 0 && self.reject_disable {
                return;
            }
            match offset {
                pch::IMC => {
                    let ims = self.register(pch::IMS);
                    self.regs.insert(pch::IMS, ims & !value);
                }
                pch::IMS => {
                    let ims = self.register(pch::IMS);
                    self.regs.insert(pch::IMS, ims | value);
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
        }

        fn wait(&mut self) -> Result<(), &'static str> {
            self.waits += 1;
            self.trace.push(('T', 0, self.waits as u32));
            if self.waits >= 4 {
                Err("PCIe master drain timeout")
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn pch_reuse_t450_trace_preserves_shared_state_and_hardware_bits() {
        let mut io = Mock::t450();
        let before = io.regs.clone();
        let plan = pch::prepare(&mut io).unwrap();
        assert!(plan.rx_includes_fcs);
        assert_eq!(io.waits, 2);
        for offset in [0x5820, 0x5860, 0xf00, pch::FWSM, 0x5400, 0x5404] {
            assert_eq!(io.register(offset), before[&offset]);
            assert!(!io
                .trace
                .iter()
                .any(|&(kind, reg, _)| kind == 'W' && reg == offset));
        }
        let thresholds = 0x013f_3f3f;
        for offset in [pch::TXDCTL0, pch::TXDCTL1, pch::RXDCTL] {
            assert_eq!(
                io.register(offset) & !thresholds,
                before[&offset] & !thresholds
            );
            assert_eq!(io.register(offset) & thresholds, 0x0101_011f);
        }
        assert_eq!(io.register(pch::TCTL), 0x3103_f0f8);
        assert_eq!(io.register(pch::RCTL), 1 << 15);
        assert_eq!(io.register(pch::MRQC), 0x00ff_0000);
        assert_eq!(
            io.register(pch::RFCTL),
            (before[&pch::RFCTL] & !(1 << 15)) | 0xc0
        );
        assert_eq!(io.register(pch::TIPG) & 0xc000_0000, 0xc000_0000);
        assert_eq!(io.register(pch::IMS), 0);
        let drained = io
            .trace
            .iter()
            .position(|&(kind, reg, val)| kind == 'R' && reg == pch::STATUS && val & (1 << 19) == 0)
            .unwrap();
        let configured = io
            .trace
            .iter()
            .position(|&(kind, reg, _)| kind == 'W' && reg == pch::CTRL_EXT)
            .unwrap();
        assert!(drained < configured);
        assert!(io
            .trace
            .iter()
            .filter(|&&(kind, _, _)| kind == 'W')
            .all(|&(_, reg, val)| {
                match reg {
                    pch::RCTL | pch::TCTL => val & 2 == 0,
                    0x2800..=0x2818 | 0x3800..=0x3818 => false,
                    _ => true,
                }
            }));
        // The production caller publishes initialized RX/TX rings here.
        io.trace.push(('P', 0, 0));
        plan.enable_after_publish(&mut io);
        let published = io
            .trace
            .iter()
            .position(|&(kind, _, _)| kind == 'P')
            .unwrap();
        assert!(io
            .trace
            .iter()
            .enumerate()
            .all(|(index, &(kind, reg, val))| {
                kind != 'W'
                    || !matches!(reg, pch::RCTL | pch::TCTL)
                    || val & 2 == 0
                    || index > published
            }));
        assert_eq!(io.register(pch::RCTL), (1 << 15) | 2);
        assert_eq!(io.register(pch::TCTL), 0x3103_f0fa);
        assert_eq!(io.register(pch::CTRL) & 4, 0);
        assert_eq!(io.register(pch::CTRL) & ((1 << 26) | (1 << 31)), 0);
    }

    #[test]
    fn pch_reuse_master_timeout_restores_ctrl_and_interrupt_mask() {
        let mut io = Mock::t450();
        let before = io.regs.clone();
        io.drain_after = None;
        assert!(matches!(
            pch::prepare(&mut io),
            Err("PCIe master drain timeout")
        ));
        assert_eq!(io.waits, 4);
        assert_eq!(io.regs, before);
        assert!(!io
            .trace
            .iter()
            .any(|&(kind, reg, _)| kind == 'W' && reg == pch::CTRL_EXT));
    }

    #[test]
    fn pch_reuse_failed_config_write_restores_changed_prefix() {
        let mut io = Mock::t450();
        let before = io.regs.clone();
        io.reject = Some(pch::RFCTL);
        assert!(matches!(
            pch::prepare(&mut io),
            Err("I218-V host configuration write rejected")
        ));
        for (&offset, &old) in &before {
            if offset != pch::STATUS {
                assert_eq!(io.register(offset), old, "register {offset:x}");
            }
        }
        assert!(!io
            .trace
            .iter()
            .any(|&(kind, reg, _)| kind == 'W' && reg == pch::TXDCTL0));
    }

    #[test]
    fn pch_reuse_rollback_preserves_unrelated_changes_after_snapshot() {
        let mut io = Mock::t450();
        let old_ext = io.register(pch::CTRL_EXT);
        let old_ctrl = io.register(pch::CTRL);
        io.reject = Some(pch::RFCTL);
        io.unrelated_change_on_reject = true;
        assert!(matches!(
            pch::prepare(&mut io),
            Err("I218-V host configuration write rejected")
        ));
        assert_eq!(io.register(pch::CTRL_EXT), old_ext | 0x80);
        assert_eq!(io.register(pch::CTRL), old_ctrl | 0x20);
        assert_eq!(io.register(pch::IMS), 0x480);
        assert!(!io.trace.iter().any(|&(kind, reg, _)| {
            kind == 'W' && matches!(reg, 0x2800..=0x2818 | 0x3800..=0x3818)
        }));
    }

    #[test]
    fn pch_reuse_rechecks_queue_and_link_after_master_drain() {
        for race_rx in [false, true] {
            let mut io = Mock::t450();
            io.race_rx = race_rx;
            io.lose_link = !race_rx;
            let error = if race_rx {
                "RX/TX already active"
            } else {
                "I218-V firmware link down"
            };
            assert!(matches!(pch::prepare(&mut io), Err(value) if value == error));
            assert_eq!(io.register(pch::CTRL), 0x0018_0240);
            assert_eq!(io.register(pch::IMS), 0x480);
            assert!(!io
                .trace
                .iter()
                .any(|&(kind, reg, _)| kind == 'W' && reg == pch::CTRL_EXT));
        }
    }

    #[test]
    fn pch_reuse_rejects_missing_disable_ack_and_unready_initial_state() {
        let mut io = Mock::t450();
        io.reject_disable = true;
        assert!(matches!(
            pch::prepare(&mut io),
            Err("I218-V PCIe master disable not acknowledged")
        ));
        assert_eq!(io.register(pch::IMS), 0x480);
        for (reg, value, error) in [
            (pch::STATUS, 0, "I218-V firmware link down"),
            (pch::CTRL, 1 << 26, "controller in reset"),
            (pch::RCTL, 2, "RX/TX already active"),
            (0x2908, 128, "queue 1 configured"),
            (0x3908, 128, "queue 1 configured"),
        ] {
            let mut io = Mock::t450();
            io.regs.insert(reg, value);
            assert!(matches!(pch::prepare(&mut io), Err(value) if value == error));
            assert!(!io.trace.iter().any(|&(kind, _, _)| kind == 'W'));
        }
    }

    #[test]
    fn pch_reuse_sets_required_fields_when_firmware_left_them_clear() {
        let mut io = Mock::t450();
        for offset in [
            pch::CTRL_EXT,
            pch::RFCTL,
            pch::TCTL,
            pch::TXDCTL0,
            pch::TXDCTL1,
            pch::RXDCTL,
        ] {
            io.regs.insert(offset, 0);
        }
        let plan = pch::prepare(&mut io).unwrap();
        assert_eq!(io.register(pch::CTRL_EXT), 0x1002_0000);
        assert_eq!(io.register(pch::RFCTL), 0xc0);
        assert_eq!(io.register(pch::TXDCTL0), 0x0141_011f);
        assert_eq!(io.register(pch::TXDCTL1), 0x0141_011f);
        assert_eq!(io.register(pch::RXDCTL), 0x0101_011f);
        assert_eq!(io.register(pch::TCTL), 0x0103_f0f8);
        plan.enable_after_publish(&mut io);
        assert_eq!(io.register(pch::TCTL), 0x0103_f0fa);
    }

    #[test]
    fn pch_reuse_tracks_crc_setting_changed_during_drain() {
        for strip in [false, true] {
            let mut io = Mock::t450();
            io.regs.insert(pch::RCTL, if strip { 0 } else { 1 << 26 });
            io.crc_after_drain = Some(strip);
            let plan = pch::prepare(&mut io).unwrap();
            assert_eq!(plan.rx_includes_fcs, !strip);
            plan.enable_after_publish(&mut io);
            assert_eq!(io.register(pch::RCTL) & (1 << 26) != 0, strip);
        }
    }

    #[test]
    fn pch_reuse_enables_pch_transmit_descriptor_counting() {
        let mut io = Mock::t450();
        for offset in [pch::TXDCTL0, pch::TXDCTL1] {
            io.regs.insert(offset, io.register(offset) & !(1 << 22));
        }
        pch::prepare(&mut io).unwrap();
        for offset in [pch::TXDCTL0, pch::TXDCTL1] {
            assert_ne!(io.register(offset) & (1 << 22), 0);
        }
    }

    #[test]
    fn pch_reuse_preserves_firmware_crc_stripping_setting() {
        let mut io = Mock::t450();
        io.regs.insert(pch::RCTL, 1 << 26);
        let plan = pch::prepare(&mut io).unwrap();
        assert!(!plan.rx_includes_fcs);
        plan.enable_after_publish(&mut io);
        assert_ne!(io.register(pch::RCTL) & (1 << 26), 0);
    }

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
    fn t450_firmware_snapshot_reports_both_handoff_obstacles() {
        let mut state = State {
            ctrl: 0x0018_0240,
            status: 0x0008_0043,
            ext: 0x115a_1006,
            fwsm: 0xe001_c25c,
            rx: 0,
            tx: 0x3003_f0f8,
            ..Default::default()
        };
        assert_eq!(link(state.status), "100 full");
        assert!(state.driver_loaded());
        assert!(state.firmware_valid());
        assert_eq!(state.firmware_mode(), 6);
        assert!(state.phy_reset_allowed());
        assert_eq!((state.rx | state.tx) & 2, 0);
        assert_eq!(
            state.check(),
            Err("driver-loaded flag set and firmware management mode active")
        );
        state.ext &= !(1 << 28);
        assert_eq!(state.check(), Err("firmware management mode active"));
        state.ext |= 1 << 28;
        state.fwsm &= !0xe;
        assert_eq!(state.check(), Err("driver-loaded flag set"));
        state.ext &= !(1 << 28);
        assert!(state.check().is_ok());
    }

    #[test]
    fn descriptor_lengths_account_for_preserved_firmware_fcs_mode() {
        assert_eq!(received_frame_len(1518, true, 1514), Some(1514));
        assert_eq!(received_frame_len(64, true, 60), Some(60));
        assert_eq!(received_frame_len(1514, false, 1514), Some(1514));
        assert_eq!(received_frame_len(1518, false, 2048), None);
        assert_eq!(received_frame_len(1519, true, 2048), None);
        assert_eq!(received_frame_len(64, true, 59), None);
        assert_eq!(received_frame_len(3, true, 2048), None);
        assert_eq!(received_frame_len(17, true, 2048), None);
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
    #[test]
    fn enable_readback_requires_working_host_dma_and_readable_registers() {
        assert!(host_ready(7, 0x00180240, 0x00080043, 2, 0x3103f0fa));
        for ctrl in [4, 1 << 26, 1 << 31, u32::MAX] {
            assert!(!host_ready(7, ctrl, 0x00080043, 2, 2));
        }
        assert!(!host_ready(u16::MAX, 0, 0x43, 2, 2));
        assert!(!host_ready(2, 0, 0x43, 2, 2));
        assert!(!host_ready(7, 0, u32::MAX, 2, 2));
        assert!(!host_ready(7, 0, 0x43, u32::MAX, 2));
        assert!(!host_ready(7, 0, 0x43, 2, u32::MAX));
        assert!(!host_ready(7, 0, 0x43, 0, 2));
        assert!(!host_ready(7, 0, 0x43, 2, 0));
    }
}
