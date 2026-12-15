//! AHCI wire fields and ownership predicates shared with the host tests.

pub const ST: u32 = 1;
pub const FRE: u32 = 1 << 4;
pub const FR: u32 = 1 << 14;
pub const CR: u32 = 1 << 15;
pub const MAX_PRD_BYTES: usize = 1 << 22;
pub const TFD_BUSY: u32 = (1 << 7) | (1 << 3); // BSY, DRQ
const SERR_DIAG_X: u32 = 1 << 26; // COMINIT / device exchanged

pub fn link_active(ssts: u32) -> bool {
    ssts & 0x0f0f == 0x0103 // DET=3, IPM=1; no restriction on speed
}

pub fn wait_boot_ready(
    mut read_ssts: impl FnMut() -> u32,
    mut read_serr: impl FnMut() -> u32,
    mut clear_serr: impl FnMut(u32),
    mut read_tfd: impl FnMut() -> u32,
    expired: impl FnMut() -> bool,
) -> bool {
    wait_for(
        || {
            if !link_active(read_ssts()) {
                return false;
            }
            let serr = read_serr();
            if serr & SERR_DIAG_X != 0 {
                // AHCI 1.3.1 §10.1.2: until DIAG.X is cleared, the initial
                // Register FIS may not update PxTFD, even with a valid PxSIG.
                // COMINIT can arrive after the initial status clear; poll the
                // link again before trusting TFD after the W1C acknowledgement.
                clear_serr(serr);
                return false;
            }
            read_tfd() & TFD_BUSY == 0
        },
        expired,
    )
}

/// Encode just DBC and IOC. Data commands additionally require an even length.
pub fn prd_byte_count(bytes: usize, interrupt: bool) -> Option<u32> {
    if !(1..=MAX_PRD_BYTES).contains(&bytes) {
        return None;
    }
    Some((bytes as u32 - 1) | (u32::from(interrupt) << 31))
}

pub fn dma_range_supported(base: u64, bytes: usize, supports_64bit: bool) -> bool {
    bytes
        .checked_sub(1)
        .and_then(|last| base.checked_add(last as u64))
        .is_some_and(|end| supports_64bit || end <= u32::MAX as u64)
}

pub fn identify_logical_sector_size(words: &[u16; 256]) -> Option<u32> {
    // As in libata: word 106 is valid only when bits 15:14 are 01b;
    // bit 12 advertises words 117:118. Bit 13 describes physical geometry.
    if words[106] & 0xD000 != 0x5000 {
        return Some(512);
    }
    let bytes = (u32::from(words[118]) << 16 | u32::from(words[117])).checked_mul(2)?;
    (bytes >= 512 && bytes.is_power_of_two()).then_some(bytes)
}

pub fn sectors_512(logical_blocks: u64, bytes_per_block: u32) -> Option<u64> {
    if bytes_per_block < 512 || !bytes_per_block.is_power_of_two() {
        return None;
    }
    logical_blocks.checked_mul(u64::from(bytes_per_block / 512))
}

/// Map a whole DiskIo request into logical blocks before any command is issued.
pub fn request_range(sector: u64, bytes: usize, blocks: u64, size: usize) -> Option<(u64, usize)> {
    if size < 512 || !size.is_power_of_two() {
        return None;
    }
    let ratio = (size / 512) as u64;
    let lba = sector / ratio;
    let offset = (sector % ratio) as usize * 512;
    let span = offset.checked_add(bytes)?;
    let end = lba.checked_add(span.div_ceil(size) as u64)?;
    (end <= blocks).then_some((lba, offset))
}

#[derive(Clone, Copy)]
pub struct PortState {
    pub cmd: u32,
    pub ci: u32,
    pub sact: u32,
}

impl PortState {
    pub fn completed(self) -> bool {
        self.cmd & ST != 0 && self.ci == 0 && self.sact == 0
    }

    pub fn stopped(self) -> bool {
        self.cmd & (ST | CR | FRE | FR) == 0 && self.ci == 0 && self.sact == 0
    }
}

/// What the driver may do with the payload after issue.
#[derive(Debug, PartialEq, Eq)]
pub enum Completion {
    Pending,
    Completed,
    Stopped,
    Unconfirmed,
}

pub fn command_completion(state: PortState) -> Completion {
    if state.completed() {
        Completion::Completed
    } else {
        Completion::Pending
    }
}

/// Both register polling and the expiry check are injected for host tests.
pub fn wait_for(mut ready: impl FnMut() -> bool, mut expired: impl FnMut() -> bool) -> bool {
    loop {
        if ready() {
            return true;
        }
        if expired() {
            return false;
        }
        core::hint::spin_loop();
    }
}

pub fn stop_port(
    mut read_state: impl FnMut() -> PortState,
    mut write_cmd: impl FnMut(u32),
    mut expired: impl FnMut() -> bool,
) -> Completion {
    // AHCI 1.3.1 §§5.3.2.10, 10.3. Clear ST and wait for CR before
    // touching FRE. CR/FR alone cannot justify reusing DMA memory.
    write_cmd(read_state().cmd & !ST);
    if !wait_for(|| read_state().cmd & (ST | CR) == 0, &mut expired) {
        return Completion::Unconfirmed;
    }
    write_cmd(read_state().cmd & !FRE);
    if wait_for(|| read_state().stopped(), expired) {
        Completion::Stopped
    } else {
        Completion::Unconfirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deadline::Deadline;

    #[test]
    fn boot_cominit_must_be_acknowledged_before_task_file_ready() {
        use std::cell::Cell;

        // COMRESET can leave a valid ATA signature in PxSIG, while PxTFD
        // still reports the BSY set by COMINIT. Model the initial FIS only
        // updating the task file once software acknowledges DIAG.X.
        let serr = Cell::new(0x0405_0000);
        let polls = Cell::new(0);
        let mut deadline = Deadline::new(0, 1000, 5);
        assert!(wait_boot_ready(
            || {
                polls.set(polls.get() + 1);
                if polls.get() == 1 {
                    0x001
                } else {
                    0x133
                }
            },
            || serr.get(),
            |value| {
                assert!(polls.get() > 1, "do not clear status before DET=3");
                assert_eq!(value, 0x0405_0000);
                serr.set(serr.get() & !value); // W1C
            },
            || {
                if serr.get() & SERR_DIAG_X != 0 || polls.get() < 3 {
                    0x80
                } else {
                    0x50
                }
            },
            || deadline.expired_at(0),
        ));
        assert_eq!(polls.get(), 3);
    }

    #[test]
    fn boot_ready_does_not_override_busy_or_a_stuck_cominit() {
        for (ssts, serr, tfd) in [
            (0x133, 0, 0x80),
            (0x133, 0, 0x08),
            (0x133, SERR_DIAG_X, 0x50),
            (0x633, 0, 0x50),
        ] {
            let mut deadline = Deadline::new(0, 1000, 3);
            assert!(!wait_boot_ready(
                || ssts,
                || serr,
                |_| {}, // acknowledgement has no effect
                || tfd,
                || deadline.expired_at(0),
            ));
        }
    }

    #[test]
    fn prd_boundaries_and_ioc() {
        assert_eq!(prd_byte_count(0, false), None);
        assert_eq!(prd_byte_count(1, false), Some(0));
        assert_eq!(prd_byte_count(512, false), Some(511));
        assert_eq!(prd_byte_count(4096, true), Some(0x8000_0fff));
        assert_eq!(prd_byte_count(MAX_PRD_BYTES, true), Some(0x803f_ffff));
        assert_eq!(prd_byte_count(MAX_PRD_BYTES + 1, false), None);
    }

    #[test]
    fn whole_dma_range_must_fit() {
        assert!(dma_range_supported(0xffff_f000, 4096, false));
        assert!(!dma_range_supported(0xffff_f000, 4097, false));
        assert!(dma_range_supported(0xffff_f000, 4097, true));
        assert!(!dma_range_supported(u64::MAX, 2, true));
        assert!(!dma_range_supported(0, 0, true));
    }

    #[test]
    fn identify_word106_validity_and_sizes() {
        let mut words = [0u16; 256];
        words[117] = 2048;
        for (validity, expected) in [(0, 512), (1, 4096), (2, 512), (3, 512)] {
            words[106] = (validity << 14) | (1 << 12);
            assert_eq!(identify_logical_sector_size(&words), Some(expected));
        }
        words[106] = 0x6003; // 512e: eight 512-byte logical blocks per physical block
        assert_eq!(identify_logical_sector_size(&words), Some(512));
        words[106] = 0x7003; // bit 13 has no effect on the logical size
        assert_eq!(identify_logical_sector_size(&words), Some(4096));
        words[117] = 256;
        assert_eq!(identify_logical_sector_size(&words), Some(512));
        for invalid in [0, 255, 513] {
            words[117] = invalid;
            assert_eq!(identify_logical_sector_size(&words), None);
        }
        words[117] = 0;
        words[118] = 1;
        assert_eq!(identify_logical_sector_size(&words), Some(131_072));
        words[118] = 0x8000;
        assert_eq!(identify_logical_sector_size(&words), None);
    }

    #[test]
    fn diskio_capacity_scaling() {
        let mut words = [0u16; 256];
        words[117] = 2048;
        for (word106, expected) in [(0x4000, 100), (0x6003, 100), (0x5000, 800)] {
            words[106] = word106;
            assert_eq!(
                sectors_512(100, identify_logical_sector_size(&words).unwrap()),
                Some(expected)
            );
        }
        assert_eq!(sectors_512(u64::MAX, 512), Some(u64::MAX));
        assert_eq!(sectors_512(u64::MAX / 8, 4096), Some(u64::MAX - 7));
        assert_eq!(sectors_512(u64::MAX / 8 + 1, 4096), None);
        assert_eq!(sectors_512(100, 768), None);
    }

    #[test]
    fn diskio_checks_entire_4kn_request() {
        assert_eq!(request_range(8, 4096, 2, 4096), Some((1, 0)));
        assert_eq!(request_range(15, 512, 2, 4096), Some((1, 3584)));
        assert_eq!(request_range(15, 513, 2, 4096), None);
        assert_eq!(request_range(16, 1, 2, 4096), None);
        assert_eq!(request_range(7, usize::MAX, 2, 4096), None);
        assert_eq!(request_range(u64::MAX, 512, u64::MAX, 512), None);
    }

    #[test]
    fn busy_and_stop_waits_have_deadlines_with_or_without_clock() {
        let mut deadline = Deadline::new(0, 500, 3);
        let mut reads = 0;
        let mut cmd = ST | CR | FRE | FR;
        assert!(!wait_for(
            || {
                reads += 1;
                if reads == 2 {
                    cmd &= !ST;
                }
                cmd & (ST | CR) == 0
            },
            || deadline.expired_at(0)
        ));
        assert_eq!(reads, 4);

        let mut deadline = Deadline::new(0, 3, 100);
        let mut now = 0;
        assert!(!wait_for(
            || false,
            || {
                // permanently busy TFD
                now += 1;
                deadline.expired_at(now)
            }
        ));
        assert_eq!(now, 3);
    }

    #[test]
    fn ownership_requires_running_completion_or_fully_stopped_port() {
        let idle = PortState {
            cmd: ST | CR | FRE | FR,
            ci: 0,
            sact: 0,
        };
        assert_eq!(command_completion(idle), Completion::Completed);
        assert_eq!(
            command_completion(PortState { ci: 1, ..idle }),
            Completion::Pending
        );
        assert_eq!(
            command_completion(PortState { sact: 1, ..idle }),
            Completion::Pending
        );
        let stopped = PortState {
            cmd: 0,
            ci: 0,
            sact: 0,
        };
        assert_eq!(command_completion(stopped), Completion::Pending);
        assert!(stopped.stopped());
        for cmd in [ST, CR, FRE, FR] {
            assert!(!PortState { cmd, ..stopped }.stopped());
        }
        assert!(!PortState { ci: 2, ..stopped }.stopped());
        assert!(!PortState { sact: 2, ..stopped }.stopped());
    }

    #[test]
    fn stop_orders_st_before_fre_and_requires_readback() {
        use std::cell::Cell;

        for (stuck, expected) in [
            (0, Completion::Stopped),
            (ST, Completion::Unconfirmed),
            (CR, Completion::Unconfirmed),
            (FRE, Completion::Unconfirmed),
            (FR, Completion::Unconfirmed),
        ] {
            let cmd = Cell::new(ST | CR | FRE | FR);
            let mut writes = 0;
            let mut deadline = Deadline::new(0, 500, 3);
            let result = stop_port(
                || PortState {
                    cmd: cmd.get(),
                    ci: 0,
                    sact: 0,
                },
                |value| {
                    writes += 1;
                    if writes == 1 {
                        assert_eq!(value & (ST | FRE), FRE);
                        cmd.set((value & !CR) | stuck);
                    } else {
                        assert_eq!(cmd.get() & (ST | CR), 0);
                        assert_eq!(value & (ST | FRE), 0);
                        cmd.set((value & !FR) | stuck);
                    }
                },
                || deadline.expired_at(0),
            );
            assert_eq!(result, expected);
            assert_eq!(writes, if stuck & (ST | CR) == 0 { 2 } else { 1 });
        }
    }

    #[test]
    fn late_dma_cannot_touch_caller_or_reallocated_pages() {
        use std::cell::Cell;

        // Frame 0 is the DMA bounce and frame 1 is caller storage. A
        // release permits a mock allocator to reuse frame 0 immediately.
        let memory = [Cell::new([0; 8]), Cell::new([0xa5; 8])];
        let mut driver_frame = Some(0);
        let prd_target = driver_frame.unwrap();
        let read_result = [0x5a; 8];
        let cmd = Cell::new(ST | FRE | CR | FR);
        let state = || PortState {
            cmd: cmd.get(),
            ci: 1,
            sact: 0,
        };
        let mut deadline = Deadline::new(0, 500, 3);
        assert!(!wait_for(
            || command_completion(state()) == Completion::Completed,
            || deadline.expired_at(0)
        ));
        let mut stop_deadline = Deadline::new(0, 500, 3);
        let recovery = stop_port(
            state,
            |value| cmd.set(value & !(CR | FR)),
            || stop_deadline.expired_at(0),
        );
        assert_eq!(cmd.get(), 0); // engine readback alone would pass
        assert_eq!(recovery, Completion::Unconfirmed);
        if recovery == Completion::Stopped {
            driver_frame.take();
        }
        let next_allocation = if driver_frame.is_none() { 0 } else { 1 };
        memory[prd_target].set([0xde; 8]); // late DMA write after deadline
        assert_eq!(driver_frame, Some(0));
        assert_eq!(memory[next_allocation].get(), [0xa5; 8]);
        assert_eq!(read_result, [0x5a; 8]);
    }
}
