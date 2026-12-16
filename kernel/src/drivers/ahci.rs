//! Polling AHCI driver. One non-NCQ command in slot 0 per port.

use super::ahci_protocol::{
    command_completion, dma_range_supported, identify_logical_sector_size, link_active,
    prd_byte_count, request_range, sectors_512, stop_port, wait_boot_ready, wait_for, Completion,
    PortState, CR, FRE, ST, TFD_BUSY,
};
use crate::{
    fs::{disk::DiskIo, vfs::FsError},
    memory::{dma::DmaBuffer, paging},
    println,
};
use alloc::{string::String, vec::Vec};
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

const HBA_CAP: u64 = 0x00;
const HBA_GHC: u64 = 0x04;
const HBA_PI: u64 = 0x0c;
const HBA_VS: u64 = 0x10;
const HBA_CAP2: u64 = 0x24;
const HBA_BOHC: u64 = 0x28;
const CAP2_BOH: u32 = 1;
const BOHC_BOS: u32 = 1;
const BOHC_OOS: u32 = 1 << 1;
const BOHC_OOC: u32 = 1 << 3;
const BOHC_BB: u32 = 1 << 4;
const CAP_S64A: u32 = 1 << 31;
const GHC_HR: u32 = 1;
const GHC_AE: u32 = 1 << 31;

const PORT_CLB: u64 = 0x00;
const PORT_FB: u64 = 0x08;
const PORT_IS: u64 = 0x10;
const PORT_IE: u64 = 0x14;
const PORT_CMD: u64 = 0x18;
const PORT_TFD: u64 = 0x20;
const PORT_SIG: u64 = 0x24;
const PORT_SSTS: u64 = 0x28;
const PORT_SCTL: u64 = 0x2c;
const PORT_SERR: u64 = 0x30;
const PORT_SACT: u64 = 0x34;
const PORT_CI: u64 = 0x38;

const TFD_ERROR: u32 = (1 << 5) | 1; // DF, ERR
const IS_ERROR: u32 = 0x7d80_0000; // TFES, HBFS, HBDS, IFS, INFS, OFS, IPMS
const READY_MS: u64 = 1_000;
const COMMAND_MS: u64 = 2_000;
const STOP_MS: u64 = 500;

// One page for command list (1 KiB), received FIS (256 B) and the command
// table (128 B alignment), followed by a page-aligned bounce region.
const FIS_OFFSET: usize = 0x400;
const TABLE_OFFSET: usize = 0x500;
const DATA_OFFSET: usize = 0x1000;
const BOUNCE_BYTES: usize = 64 * 1024;
const ATAPI_MAX_BYTES: usize = 0xfffe;
const MAX_LOGICAL_BYTES: usize = 4096;

static INIT_STARTED: AtomicBool = AtomicBool::new(false);
static HBA_BASE: AtomicU64 = AtomicU64::new(0);
static PORT_MASK: AtomicU32 = AtomicU32::new(0);
static PORTS: [Mutex<Option<PortDma>>; 32] = [const { Mutex::new(None) }; 32];
static DISK_INFO: Mutex<Vec<DiskInfo>> = Mutex::new(Vec::new());
static ATAPI_PORTS: Mutex<Vec<(u32, u64, u32)>> = Mutex::new(Vec::new());

unsafe fn hba_read(offset: u64) -> u32 {
    let address = HBA_BASE.load(Ordering::Relaxed) + offset;
    core::ptr::read_volatile(address as *const u32)
}

unsafe fn hba_write(offset: u64, value: u32) {
    let address = HBA_BASE.load(Ordering::Relaxed) + offset;
    core::ptr::write_volatile(address as *mut u32, value);
}

#[derive(Clone, Copy)]
struct Port(u32);

impl Port {
    unsafe fn read(self, register: u64) -> u32 {
        hba_read(0x100 + u64::from(self.0) * 0x80 + register)
    }

    unsafe fn write(self, register: u64, value: u32) {
        hba_write(0x100 + u64::from(self.0) * 0x80 + register, value);
    }

    unsafe fn write_addr(self, register: u64, address: u64) {
        self.write(register, address as u32);
        self.write(register + 4, (address >> 32) as u32);
    }

    unsafe fn state(self) -> PortState {
        PortState {
            ci: self.read(PORT_CI),
            sact: self.read(PORT_SACT),
            cmd: self.read(PORT_CMD),
        }
    }

    unsafe fn wait_ready(self) -> bool {
        wait_ms(READY_MS, || self.read(PORT_TFD) & TFD_BUSY == 0)
    }

    unsafe fn wait_probe_ready(self) -> bool {
        let mut deadline = crate::timer::deadline_ms(READY_MS);
        wait_boot_ready(
            || self.read(PORT_SSTS),
            || self.read(PORT_SERR),
            |serr| self.write(PORT_SERR, serr),
            || self.read(PORT_TFD),
            || deadline.expired(),
        )
    }

    unsafe fn probe_failure(self, attempt: usize, reason: &str) {
        let state = self.state();
        println!(
            "[AHCI] Port {}: probe {}/3: {} (SSTS={:#x} SIG={:#x} TFD={:#x} SERR={:#x} IS={:#x} CMD={:#x} CI={:#x} SACT={:#x})",
            self.0, attempt + 1, reason, self.read(PORT_SSTS), self.read(PORT_SIG),
            self.read(PORT_TFD), self.read(PORT_SERR), self.read(PORT_IS), state.cmd, state.ci, state.sact
        );
    }

    unsafe fn clear_status(self) {
        self.write(PORT_SERR, u32::MAX);
        self.write(PORT_IS, u32::MAX);
    }

    unsafe fn comreset(self) -> bool {
        // Boot-only link reset. ST/CR must be clear. FRE can remain set so
        // the signature FIS lands in the driver's permanent receive area.
        let state = self.state();
        if state.cmd & (ST | CR | FRE) != FRE || state.ci != 0 || state.sact != 0 {
            return false;
        }
        let ctl = self.read(PORT_SCTL) & !0xf;
        self.write(PORT_SCTL, ctl | 1);
        let asserted = self.read(PORT_SCTL) & 0xf == 1;
        let held = asserted && crate::timer::delay_early_ms(1);
        self.write(PORT_SCTL, ctl);
        if !held || self.read(PORT_SCTL) & 0xf != 0 {
            return false;
        }
        // Empty ports have a smaller budget. A port reporting a device but
        // still negotiating gets the full link deadline.
        let mut empty = crate::timer::deadline_ms(100);
        let mut link = crate::timer::deadline_ms(READY_MS);
        if !wait_for(
            || link_active(self.read(PORT_SSTS)),
            || {
                let empty_expired = empty.expired();
                (self.read(PORT_SSTS) & 0xf == 0 && empty_expired) || link.expired()
            },
        ) {
            return false;
        }
        // AHCI 1.3.1 §10.4.2: acknowledge the errors/diagnostics from
        // COMRESET after the PHY is up, *before* waiting for PxTFD.
        self.clear_status();
        true
    }

    unsafe fn stop(self) -> Completion {
        let mut deadline = crate::timer::deadline_ms(STOP_MS);
        stop_port(
            || self.state(),
            |cmd| self.write(PORT_CMD, cmd),
            || deadline.expired(),
        )
    }
}

fn wait_ms(ms: u64, ready: impl FnMut() -> bool) -> bool {
    let mut deadline = crate::timer::deadline_ms(ms);
    wait_for(ready, || deadline.expired())
}

struct PortDma {
    port: Port,
    // There is no teardown path in this driver. Once allocated and checked,
    // these pages stay reserved, including after normal command completion.
    memory: ManuallyDrop<DmaBuffer>,
    disabled: bool,
}

// The allocation has no CPU references escaping this owner. The per-port
// slot grants exclusive CPU access, and the issue protocol governs DMA.
unsafe impl Send for PortDma {}

/// Thread-only entry point. IRQ handlers do not submit AHCI commands. The
/// try-lock takes storage out of the slot before any I/O or deadline polling.
/// Concurrent or reentrant access to slot 0 returns Busy without spinning.
fn with_port<R>(
    port: u32,
    run: impl FnOnce(&mut PortDma) -> Result<R, FsError>,
) -> Result<R, FsError> {
    let slot = PORTS.get(port as usize).ok_or(FsError::IoError)?;
    let mut storage = slot
        .try_lock()
        .ok_or(FsError::Busy)?
        .take()
        .ok_or(FsError::Busy)?;
    let result = if storage.disabled {
        Err(FsError::IoError)
    } else {
        run(&mut storage)
    };
    *slot.lock() = Some(storage);
    result
}

enum Transfer<'a> {
    None,
    Read { buffer: &'a mut [u8], offset: usize },
    Write(&'a [u8]),
}

#[derive(Clone, Copy)]
enum Command<'a> {
    Flush,
    Identify,
    Ata { lba: u64, count: u16 },
    Packet(&'a [u8]),
}

impl PortDma {
    fn new(port: Port, supports_64bit: bool) -> Option<Self> {
        let memory = DmaBuffer::allocate(DATA_OFFSET + BOUNCE_BYTES)?;
        if !dma_range_supported(
            memory.physical_address() as u64,
            memory.allocated_len(),
            supports_64bit,
        ) {
            println!(
                "[AHCI] Port {}: DMA allocation outside HBA address range",
                port.0
            );
            return None;
        }
        Some(Self {
            port,
            memory: ManuallyDrop::new(memory),
            disabled: false,
        })
    }

    /// Publish descriptors only when the boot reset left both engines and
    /// every slot idle. PortDma is retained for the entire boot thereafter.
    unsafe fn install(&self) {
        let base = self.memory.physical_address() as u64;
        self.port.write(PORT_IE, 0);
        self.port.write_addr(PORT_CLB, base);
        self.port.write_addr(PORT_FB, base + FIS_OFFSET as u64);
        fence(Ordering::SeqCst);
    }

    unsafe fn start(&self) -> bool {
        let port = self.port;
        let state = port.state();
        if state.ci != 0 || state.sact != 0 {
            return false;
        }
        if state.cmd & ST != 0 {
            return state.cmd & FRE != 0 && port.wait_ready();
        }
        if state.cmd & CR != 0 || !link_active(port.read(PORT_SSTS)) {
            return false;
        }
        port.write(PORT_CMD, state.cmd | FRE);
        if port.read(PORT_CMD) & FRE == 0 || !port.wait_ready() {
            return false;
        }
        port.write(PORT_CMD, port.read(PORT_CMD) | ST);
        port.read(PORT_CMD) & (ST | FRE) == ST | FRE
    }

    unsafe fn prepare(&mut self, command: Command<'_>, transfer: &Transfer<'_>, bytes: usize) {
        let base = self.memory.physical_address() as u64;
        let ptr = self.memory.as_mut_ptr();
        let mut fis = [0u8; 20];
        fis[0] = 0x27; // Register H2D
        fis[1] = 0x80; // Command FIS, PMP=0
        let write = matches!(transfer, Transfer::Write(_));
        let mut header_flags = 5u32 | (u32::from(write) << 6);
        let table = ptr.add(TABLE_OFFSET);
        core::ptr::write_bytes(table, 0, 128 + 16);
        match command {
            Command::Flush => fis[2] = 0xea, // FLUSH CACHE EXT
            Command::Identify => fis[2] = 0xec,
            Command::Ata { lba, count } => {
                fis[2] = if write { 0x35 } else { 0x25 }; // WRITE/READ DMA EXT
                let lba = lba.to_le_bytes();
                fis[4..7].copy_from_slice(&lba[..3]);
                fis[7] = 1 << 6; // LBA mode
                fis[8..11].copy_from_slice(&lba[3..6]);
                fis[12..14].copy_from_slice(&count.to_le_bytes());
            }
            Command::Packet(cdb) => {
                fis[2] = 0xa0;
                fis[3] = 1; // DMA protocol
                fis[5..7].copy_from_slice(&(bytes as u16).to_le_bytes());
                header_flags |= 1 << 5; // ATAPI
                core::ptr::copy_nonoverlapping(cdb.as_ptr(), table.add(0x40), cdb.len());
            }
        }
        core::ptr::copy_nonoverlapping(fis.as_ptr(), table, fis.len());
        let data_addr = base + DATA_OFFSET as u64;
        let prd = table.add(0x80).cast::<u32>();
        if bytes != 0 {
            prd.write(data_addr as u32);
            prd.add(1).write((data_addr >> 32) as u32);
            prd.add(3).write(prd_byte_count(bytes, false).unwrap());
        }

        let table_addr = base + TABLE_OFFSET as u64;
        let header = ptr.cast::<u32>();
        core::ptr::write_bytes(header, 0, 8);
        // No PRDT for FLUSH. C (Clear Busy upon R_OK) must stay clear, otherwise
        // PxCI can clear after CFIS transmission, before the payload moves.
        header.write(header_flags | (u32::from(bytes != 0) << 16));
        header.add(2).write(table_addr as u32);
        header.add(3).write((table_addr >> 32) as u32);
        if let Transfer::Write(buffer) = transfer {
            core::ptr::copy_nonoverlapping(buffer.as_ptr(), ptr.add(DATA_OFFSET), bytes);
        }
    }

    fn execute(
        &mut self,
        command: Command<'_>,
        transfer: Transfer<'_>,
        bytes: usize,
    ) -> Result<(), FsError> {
        let flush = matches!(command, Command::Flush);
        if self.disabled || (!flush && !(2..=BOUNCE_BYTES).contains(&bytes)) || bytes % 2 != 0 {
            return Err(FsError::IoError);
        }
        let valid = match &transfer {
            Transfer::None => flush && bytes == 0,
            Transfer::Read { buffer, offset } => offset
                .checked_add(buffer.len())
                .is_some_and(|end| end <= bytes),
            Transfer::Write(buffer) => buffer.len() == bytes,
        };
        if !valid
            || matches!(command, Command::Packet(cdb) if cdb.is_empty() || cdb.len() > 16 || bytes > ATAPI_MAX_BYTES)
        {
            return Err(FsError::IoError);
        }
        let port = self.port;
        unsafe {
            if !self.start() {
                return Err(FsError::IoError); // This call has not issued DMA.
            }
            port.clear_status();
            self.prepare(command, &transfer, bytes);
            fence(Ordering::SeqCst);
            port.write(PORT_CI, 1); // only write to PxCI: issue slot 0

            let mut status = 0;
            let signalled = wait_ms(COMMAND_MS, || {
                let state = port.state();
                status = port.read(PORT_IS);
                command_completion(state) == Completion::Completed || status & IS_ERROR != 0
            });
            let completed = signalled && command_completion(port.state()) == Completion::Completed;
            if !completed {
                let stopped = port.stop();
                if stopped != Completion::Stopped {
                    self.disabled = true;
                    unconfirmed_dma(port);
                }
                // Stop confirmed. Retire the port and leave its DMA memory
                // intact. A stopped HBA does not reset the SATA device.
                self.disabled = true;
                println!(
                    "[AHCI] Port {}: {} with command pending, port stopped and disabled (IS={:#x})",
                    port.0,
                    if signalled {
                        "command error"
                    } else {
                        "timeout"
                    },
                    status
                );
                return Err(FsError::IoError);
            }

            // Read status after completion, before touching the payload.
            status |= port.read(PORT_IS);
            let tfd = port.read(PORT_TFD);
            fence(Ordering::SeqCst);
            let prdbc = core::ptr::read_volatile(self.memory.as_ptr().cast::<u32>().add(1));
            if status & IS_ERROR != 0
                || tfd & (TFD_ERROR | TFD_BUSY) != 0
                || prdbc as usize != bytes
            {
                println!(
                    "[AHCI] Port {}: {} failed (IS={:#x} TFD={:#x} SERR={:#x}, DMA {}/{} B)",
                    port.0,
                    if matches!(transfer, Transfer::Write(_)) { "write" } else { "read" },
                    status, tfd, port.read(PORT_SERR), prdbc, bytes
                );
                return Err(FsError::IoError);
            }
            if let Transfer::Read { buffer, offset } = transfer {
                let source = self.memory.as_ptr().add(DATA_OFFSET + offset);
                core::ptr::copy_nonoverlapping(source, buffer.as_mut_ptr(), buffer.len());
            }
        }
        Ok(())
    }
}

fn unconfirmed_dma(port: Port) -> ! {
    // A late DMA may still use any part of PortDma. The port slot remains
    // checked out and its PMM pages remain reserved. Leave IRQs as they were.
    let state = unsafe { port.state() };
    println!(
        "[AHCI] Port {}: FAIL-STOP, DMA ownership unconfirmed (CMD={:#x} CI={:#x} SACT={:#x})",
        port.0, state.cmd, state.ci, state.sact
    );
    loop {
        core::hint::spin_loop();
    }
}

pub fn init() {
    // The only HBA reset is here, before publishing any port to I/O.
    if INIT_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(device) = super::pci::find_all_devices_by_class(0x01, 0x06)
        .into_iter()
        .find(|dev| dev.prog_if == 1)
    else {
        println!("[AHCI] No AHCI controller found");
        return;
    };
    let abar = device.bar_phys[5];
    let Some(address) = paging::hhdm_offset().checked_add(abar) else {
        return;
    };
    if abar == 0 || device.bar5 & 7 != 0 || paging::virt_to_phys(address) != Some(abar) {
        println!("[AHCI] Invalid or unmapped ABAR");
        return;
    }
    unsafe {
        super::pci::enable_bus_master(device.bus, device.dev, device.func);
        if super::pci::pci_read_u16_config(device.bus, device.dev, device.func, 0x04) & 6 != 6 {
            println!("[AHCI] PCI memory or DMA enable failed");
            return;
        }
        HBA_BASE.store(address, Ordering::Release);
        if !init_hba() {
            HBA_BASE.store(0, Ordering::Release);
            return;
        }
        let cap = hba_read(HBA_CAP);
        let pi = hba_read(HBA_PI);
        println!(
            "[AHCI] ABAR: phys={:#x} ports={:#x} 64-bit={}",
            abar,
            pi,
            cap & CAP_S64A != 0
        );
        for index in 0..32 {
            let port = Port(index);
            if pi & (1 << index) == 0 {
                continue;
            }
            let end = 0x100 + u64::from(index) * 0x80 + PORT_CI + 3;
            let mapped_end = address.checked_add(end).and_then(paging::virt_to_phys);
            if mapped_end.is_none() || mapped_end != abar.checked_add(end) {
                println!("[AHCI] Port {}: unmapped register range", index);
                return;
            }
            if !port.state().stopped() {
                println!("[AHCI] Port {}: not quiescent after boot HBA reset", index);
                return;
            }
        }
        PORT_MASK.store(pi, Ordering::Release);
        for index in 0..32 {
            if pi & (1 << index) == 0 {
                continue;
            }
            let port = Port(index);
            let Some(mut storage) = PortDma::new(port, cap & CAP_S64A != 0) else {
                println!("[AHCI] Port {}: could not prepare DMA memory", index);
                continue;
            };
            storage.install();
            probe_port(&mut storage);
            *PORTS[index as usize].lock() = Some(storage);
        }
    }
    println!("[AHCI] {} active ports", DISK_INFO.lock().len());
}

unsafe fn init_hba() -> bool {
    // AE precedes HR. GHC.IE stays clear since this driver is polling-only.
    if !wait_ms(1_000, || hba_read(HBA_GHC) & GHC_HR == 0) {
        println!("[AHCI] HBA already in reset and did not finish");
        return false;
    }
    hba_write(HBA_GHC, GHC_AE);
    if !wait_ms(100, || hba_read(HBA_GHC) & GHC_AE != 0) {
        println!("[AHCI] Cannot enable AHCI mode");
        return false;
    }
    if hba_read(HBA_VS) >= 0x0001_0200 && hba_read(HBA_CAP2) & CAP2_BOH != 0 {
        // AHCI 1.3.1 §10.6. Never reset on a failed firmware handoff. Do not
        // echo OOC (write-one-to-clear) or overwrite firmware's BOS/BB bits.
        let ownership = hba_read(HBA_BOHC);
        hba_write(HBA_BOHC, (ownership & !BOHC_OOC) | BOHC_OOS);
        if !wait_ms(2_000, || {
            hba_read(HBA_BOHC) & (BOHC_BOS | BOHC_OOS | BOHC_BB) == BOHC_OOS
        }) {
            println!("[AHCI] Firmware ownership handoff incomplete");
            return false;
        }
    }
    hba_write(HBA_GHC, GHC_AE | GHC_HR);
    if !wait_ms(1_000, || hba_read(HBA_GHC) & GHC_HR == 0) {
        println!("[AHCI] HBA reset timeout");
        return false;
    }
    hba_write(HBA_GHC, GHC_AE);
    hba_read(HBA_GHC) & GHC_AE != 0
}

unsafe fn probe_port(storage: &mut PortDma) {
    let port = storage.port;
    for attempt in 0..3 {
        if storage.disabled {
            return;
        }
        let reset = attempt > 0 || !link_active(port.read(PORT_SSTS));
        if reset {
            // This path runs only at boot. Never reset a live registered
            // device, or use COMRESET to declare DMA safe to reclaim.
            if port.stop() != Completion::Stopped {
                storage.disabled = true;
                port.probe_failure(attempt, "port did not stop before COMRESET");
                return; // No pending command. Retain the installed FIS region.
            }
        }
        // With the command engine stopped and the permanent FB installed,
        // clear stale connect status before the FRE edge so the HBA may
        // post a signature FIS already kept in its receive FIFO (§5.3.2.3).
        port.clear_status();
        port.write(PORT_CMD, port.read(PORT_CMD) | FRE);
        if port.read(PORT_CMD) & FRE == 0 {
            port.probe_failure(attempt, "FIS reception did not enable");
            return;
        }
        if reset && !port.comreset() {
            port.probe_failure(attempt, "no SATA link after bounded COMRESET");
            return;
        }
        if !port.wait_probe_ready() {
            port.probe_failure(attempt, "link/task file not ready before command issue");
            continue;
        }
        let sig = port.read(PORT_SIG);
        match sig >> 16 {
            0x9669 | 0xc33c => return, // Enclosure management or port multiplier
            _ => {}
        }
        if sig >> 16 == 0xeb14 {
            probe_atapi(storage);
            return;
        }
        if let Some(info) = identify_once(storage) {
            println!(
                "[AHCI] Port {}: ATA ({:#010x}), {} sectors of 512 B, logical {} B",
                port.0, sig, info.total_sectors, info.sector_size
            );
            DISK_INFO.lock().push(info);
            return;
        }
        if !storage.disabled && sig == u32::MAX && probe_atapi(storage) {
            return;
        }
        port.probe_failure(attempt, "no usable ATA IDENTIFY");
    }
}

fn identify_once(storage: &mut PortDma) -> Option<DiskInfo> {
    let mut data = [0u8; 512];
    storage
        .execute(
            Command::Identify,
            Transfer::Read {
                buffer: &mut data,
                offset: 0,
            },
            512,
        )
        .ok()?;
    let mut words = [0u16; 256];
    for (word, pair) in words.iter_mut().zip(data.chunks_exact(2)) {
        *word = u16::from_le_bytes([pair[0], pair[1]]);
    }
    // This driver issues DMA EXT commands only. Require the ATA LBA48 bit
    // and reject an address space that cannot be represented by those FISes.
    if words[83] & 0xc400 != 0x4400 {
        return None;
    }
    let blocks = words[100..104]
        .iter()
        .rev()
        .fold(0u64, |value, &word| (value << 16) | u64::from(word));
    if blocks == 0 || blocks > 1 << 48 {
        return None;
    }
    let sector_size = identify_logical_sector_size(&words)?;
    if sector_size as usize > MAX_LOGICAL_BYTES {
        return None;
    }
    Some(DiskInfo {
        port: storage.port.0,
        total_sectors: sectors_512(blocks, sector_size)?,
        sector_size,
        logical_blocks: blocks,
        serial: identify_string::<20>(&words[10..20]),
        model: identify_string::<40>(&words[27..47]),
    })
}

fn identify_string<const N: usize>(words: &[u16]) -> String {
    let mut raw = [0u8; N];
    for (pair, word) in raw.chunks_exact_mut(2).zip(words) {
        pair.copy_from_slice(&word.to_be_bytes());
    }
    let end = raw
        .iter()
        .rposition(|&b| b != b' ' && b != 0)
        .map_or(0, |i| i + 1);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn probe_atapi(storage: &mut PortDma) -> bool {
    let port = storage.port.0;
    let mut data = [0u8; 8];
    let cdb = [0x25u8, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // READ CAPACITY(10)
    if storage
        .execute(
            Command::Packet(&cdb),
            Transfer::Read {
                buffer: &mut data,
                offset: 0,
            },
            8,
        )
        .is_err()
    {
        println!("[AHCI] Port {}: ATAPI READ CAPACITY failed", port);
        return false;
    }
    let last_lba = u32::from_be_bytes(data[..4].try_into().unwrap());
    let block_size = u32::from_be_bytes(data[4..].try_into().unwrap());
    if last_lba == u32::MAX
        || block_size as usize > MAX_LOGICAL_BYTES
        || sectors_512(1, block_size).is_none()
    {
        return false;
    }
    let blocks = u64::from(last_lba) + 1;
    println!(
        "[AHCI] Port {}: ATAPI CD-ROM, {} blocks x {} bytes",
        port, blocks, block_size
    );
    ATAPI_PORTS.lock().push((port, blocks, block_size));
    true
}

pub fn atapi_ports() -> Vec<u32> {
    ATAPI_PORTS.lock().iter().map(|entry| entry.0).collect()
}

pub struct AtapiDisk(BlockDevice);

impl AtapiDisk {
    pub fn new(port: u32) -> Option<Self> {
        let (_, blocks, size) = ATAPI_PORTS
            .lock()
            .iter()
            .find(|entry| entry.0 == port)
            .copied()?;
        Some(Self(BlockDevice {
            port,
            blocks,
            size: size as usize,
            packet: true,
        }))
    }

    pub fn sectors_512(&self) -> u64 {
        self.0.blocks * (self.0.size as u64 / 512)
    }
}

impl DiskIo for AtapiDisk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.0.read(sector, buf)
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.0.read_lba(lba, buf)
    }
    fn sector_size(&self) -> usize {
        self.0.size
    }
    fn is_read_only(&self) -> bool {
        true
    }
}

struct AhciDisk(BlockDevice);

impl AhciDisk {
    fn from_info(info: &DiskInfo) -> Self {
        Self(BlockDevice {
            port: info.port,
            blocks: info.logical_blocks,
            size: info.sector_size as usize,
            packet: false,
        })
    }
}

pub(crate) fn register_disk(
    registration: &crate::fs::blockdev::TransportRegistration<'_>,
    info: &DiskInfo,
) -> Result<crate::fs::disk::SharedDisk, FsError> {
    registration.register(
        u64::from(info.port), info.total_sectors, false,
        alloc::boxed::Box::new(AhciDisk::from_info(info)),
    )
}

impl DiskIo for AhciDisk {
    fn flush(&mut self) -> Result<(), FsError> {
        with_port(self.0.port, |storage| storage.execute(Command::Flush, Transfer::None, 0))
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.0.read(sector, buf)
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.0.read_lba(lba, buf)
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> {
        self.0.write(sector, buf)
    }
    fn sector_size(&self) -> usize {
        self.0.size
    }
}

struct BlockDevice {
    port: u32,
    blocks: u64,
    size: usize,
    packet: bool,
}

impl BlockDevice {
    fn read_blocks(
        &self,
        storage: &mut PortDma,
        lba: u64,
        offset: usize,
        buf: &mut [u8],
    ) -> Result<(), FsError> {
        let count = (offset + buf.len()).div_ceil(self.size) as u16;
        let transfer = Transfer::Read {
            buffer: buf,
            offset,
        };
        let bytes = usize::from(count) * self.size;
        if self.packet {
            let mut cdb = [0u8; 10];
            cdb[0] = 0x28; // READ(10)
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&count.to_be_bytes());
            storage.execute(Command::Packet(&cdb), transfer, bytes)
        } else {
            storage.execute(Command::Ata { lba, count }, transfer, bytes)
        }
    }

    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let (mut lba, mut offset) =
            request_range(sector, buf.len(), self.blocks, self.size).ok_or(FsError::IoError)?;
        let max = if self.packet {
            ATAPI_MAX_BYTES
        } else {
            BOUNCE_BYTES
        } / self.size
            * self.size;
        with_port(self.port, move |storage| {
            let mut buf = buf;
            while !buf.is_empty() {
                let len = buf.len().min(max - offset);
                let (chunk, rest) = buf.split_at_mut(len);
                self.read_blocks(storage, lba, offset, chunk)?;
                lba += (offset + len).div_ceil(self.size) as u64;
                offset = 0;
                buf = rest;
            }
            Ok(())
        })
    }

    fn read_lba(&self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if lba >= self.blocks || buf.len() > self.size {
            return Err(FsError::IoError);
        }
        if buf.is_empty() {
            return Ok(());
        }
        with_port(self.port, |storage| self.read_blocks(storage, lba, 0, buf))
    }

    fn write(&self, sector: u64, mut buf: &[u8]) -> Result<(), FsError> {
        let (mut lba, mut offset) =
            request_range(sector, buf.len(), self.blocks, self.size).ok_or(FsError::IoError)?;
        with_port(self.port, |storage| {
            let mut partial = [0u8; MAX_LOGICAL_BYTES];
            while !buf.is_empty() {
                let (data, len) = if offset != 0 || buf.len() < self.size {
                    let len = buf.len().min(self.size - offset);
                    let partial = &mut partial[..self.size];
                    self.read_blocks(storage, lba, 0, partial)?;
                    partial[offset..offset + len].copy_from_slice(&buf[..len]);
                    (&partial[..], len)
                } else {
                    let len = buf.len().min(BOUNCE_BYTES) / self.size * self.size;
                    (&buf[..len], len)
                };
                let count = (data.len() / self.size) as u16;
                storage.execute(
                    Command::Ata { lba, count },
                    Transfer::Write(data),
                    data.len(),
                )?;
                lba += u64::from(count);
                offset = 0;
                buf = &buf[len..];
            }
            Ok(())
        })
    }
}

#[derive(Clone)]
pub struct DiskInfo {
    pub port: u32,
    /// Capacity in 512 B DiskIo units, independent of sector_size.
    pub total_sectors: u64,
    pub sector_size: u32,
    logical_blocks: u64,
    pub serial: String,
    pub model: String,
}

pub fn cached_disk_info(port: u32) -> Option<DiskInfo> {
    DISK_INFO
        .lock()
        .iter()
        .find(|info| info.port == port)
        .cloned()
}

pub fn get_disk_info() -> Vec<DiskInfo> {
    DISK_INFO.lock().clone()
}

pub fn active_ports() -> Vec<u32> {
    DISK_INFO.lock().iter().map(|info| info.port).collect()
}

pub struct PortReport {
    pub num: u32,
    pub ssts: u32,
    pub sig: u32,
    pub tfd: u32,
    pub serr: u32,
    pub kind: &'static str,
}

pub fn port_report() -> Vec<PortReport> {
    if HBA_BASE.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let pi = PORT_MASK.load(Ordering::Acquire);
    (0..32)
        .filter(|index| pi & (1 << index) != 0)
        .map(|num| unsafe {
            let port = Port(num);
            let sig = port.read(PORT_SIG);
            let kind = match sig >> 16 {
                0x0000 => "ATA",
                0xeb14 => "ATAPI",
                0x9669 => "SEMB",
                0xc33c => "SATA PM",
                _ => "unknown",
            };
            PortReport {
                num,
                ssts: port.read(PORT_SSTS),
                sig,
                tfd: port.read(PORT_TFD),
                serr: port.read(PORT_SERR),
                kind,
            }
        })
        .collect()
}
