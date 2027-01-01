//! Single polling Intel Ethernet queue. Only 82540EM is reset at boot.
//! PCIe/PCH handoff is explicit and leaves firmware PHY/NVM state intact.
use super::{
    intel_lan::{self, pch_reuse, State, LEGACY, PCH, PCIE},
    pci::{self, PciDevice},
};
use crate::memory::{dma::DmaBuffer, paging};
use core::{
    ptr::{read_volatile, write_volatile},
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const CTRL: u64 = 0;
const STATUS: u64 = 8;
const CTRL_EXT: u64 = 0x18;
const IMC: u64 = 0xd8;
const RCTL: u64 = 0x100;
const TCTL: u64 = 0x400;
const TIPG: u64 = 0x410;
const RX: u64 = 0x2800;
const TX: u64 = 0x3800;
const LEN: u64 = 8;
const HEAD: u64 = 0x10;
const TAIL: u64 = 0x18;
const DCTL: u64 = 0x28;
const RFCTL: u64 = 0x5008;
const RAL: u64 = 0x5400;
const RAH: u64 = 0x5404;
const MRQC: u64 = 0x5818;
const FWSM: u64 = 0x5b54;
const RESET: u32 = 1 << 26;
const SLU: u32 = 1 << 6;
const GIO_DISABLE: u32 = 4;
const DRV_LOAD: u32 = 1 << 28;
const COUNT: usize = 64;
const SIZE: usize = 2048;

#[derive(Clone, Copy)]
struct Registers(u64);
impl Registers {
    fn mapped(d: PciDevice) -> Result<Self, &'static str> {
        let phys = d.bar0_phys();
        if phys == 0 || phys & 0xfff != 0 || d.bar_phys_from_config(0) != phys {
            return Err("invalid BAR0");
        }
        let base = paging::hhdm_offset()
            .checked_add(phys)
            .ok_or("BAR0 overflow")?;
        for offset in (0..0x6000).step_by(4096) {
            let virt = base.checked_add(offset).ok_or("BAR0 overflow")?;
            if paging::virt_to_phys(virt) != Some(phys + offset) {
                return Err("BAR0 unmapped");
            }
        }
        Ok(Self(base))
    }
    fn read(self, offset: u64) -> u32 {
        unsafe { read_volatile((self.0 + offset) as *const u32) }
    }
    fn write(self, offset: u64, value: u32) {
        unsafe { write_volatile((self.0 + offset) as *mut u32, value) }
    }
    fn state(self, id: u16) -> State {
        State {
            ctrl: self.read(CTRL),
            status: self.read(STATUS),
            ext: self.read(CTRL_EXT),
            fwsm: if id == PCH { self.read(FWSM) } else { 0 },
            rx: self.read(RCTL),
            tx: self.read(TCTL),
            rx1_len: self.read(RX + 0x100 + LEN),
            tx1_len: self.read(TX + 0x100 + LEN),
        }
    }
}

struct PchIo {
    regs: Registers,
    deadline: crate::timer::Deadline,
}

impl pch_reuse::Io for PchIo {
    fn read(&mut self, offset: u64) -> u32 {
        self.regs.read(offset)
    }

    fn write(&mut self, offset: u64, value: u32) {
        self.regs.write(offset, value);
    }

    fn wait(&mut self) -> Result<(), &'static str> {
        if crate::poll_cancel() {
            return Err("I218-V handoff cancelled");
        }
        if self.deadline.expired() {
            return Err("PCIe master drain timeout");
        }
        core::hint::spin_loop();
        Ok(())
    }
}

// Both legacy descriptor formats place DD at byte 12. TX requests a
// write-back for every frame. TDH alone is not a DMA completion signal.
#[repr(C)]
struct Descriptor {
    addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    errors: u8,
    special: u16,
}
const _: () = assert!(core::mem::size_of::<Descriptor>() == 16);
struct Ring {
    desc: DmaBuffer,
    data: DmaBuffer,
    next: usize,
}
impl Ring {
    fn allocate(tx: bool) -> Option<Self> {
        let mut ring = Self {
            desc: DmaBuffer::allocate(COUNT * 16)?,
            data: DmaBuffer::allocate(COUNT * SIZE)?,
            next: 0,
        };
        for i in 0..COUNT {
            let d = ring.descriptor(i);
            unsafe {
                (*d).addr = (ring.data.physical_address() + i * SIZE) as u64;
                if tx {
                    (*d).status = 1;
                    (*d).cmd = 0x0b;
                } // RS, IFCS, EOP
            }
        }
        Some(ring)
    }
    fn descriptor(&mut self, i: usize) -> *mut Descriptor {
        unsafe { self.desc.as_mut_ptr().cast::<Descriptor>().add(i) }
    }
    fn publish(&self, r: Registers, base: u64) {
        let addr = self.desc.physical_address() as u64;
        r.write(base, addr as u32);
        r.write(base + 4, (addr >> 32) as u32);
        r.write(base + LEN, self.desc.len() as u32);
        r.write(base + HEAD, 0);
        r.write(base + TAIL, 0);
    }
}
struct Controller {
    regs: Registers,
    device: PciDevice,
    mac: [u8; 6],
    rx: Ring,
    tx: Ring,
    discarding: bool,
    rx_includes_fcs: bool,
    dropped: u64,
    busy: u64,
    ready: bool,
}
// Published rings live until shutdown. CPU access is serialized by PORT.
unsafe impl Send for Controller {}
static PORT: Mutex<Option<Controller>> = Mutex::new(None);

fn pci_command(d: PciDevice) -> u16 {
    unsafe { pci::pci_read_u16_config(d.bus, d.dev, d.func, 4) }
}
fn d0(d: PciDevice) -> bool {
    unsafe {
        let read = |off| pci::pci_read_u8_config(d.bus, d.dev, d.func, off);
        if read(6) & 0x10 == 0 {
            return d.device_id == LEGACY;
        }
        let mut cap = read(0x34);
        for _ in 0..48 {
            if !(0x40..=0xf8).contains(&cap) || cap & 3 != 0 {
                return false;
            }
            if read(cap) == 1 {
                return read(cap + 4) & 3 == 0;
            }
            cap = read(cap + 1);
        }
        false
    }
}
fn start(d: PciDevice) -> Result<[u8; 6], &'static str> {
    if PORT.lock().is_some() {
        return Err("already active");
    }
    if d.class != 2 || d.subclass != 0 || !d0(d) {
        return Err("not Ethernet in PCI D0");
    }
    let r = Registers::mapped(d)?;
    let command = pci_command(d);
    if command == 0xffff {
        return Err("PCI unavailable");
    }
    let set_command = |value| unsafe { pci::pci_write_u16_config(d.bus, d.dev, d.func, 4, value) };
    set_command(command | 2);
    let prepared = (|| {
        if pci_command(d) & 2 == 0 {
            return Err("memory decoding disabled");
        }
        if d.device_id == LEGACY {
            r.write(IMC, u32::MAX);
            r.write(CTRL, RESET);
            let mut timeout = crate::timer::deadline_ms(100);
            while r.read(CTRL) & RESET != 0 {
                if timeout.expired() {
                    return Err("reset timeout");
                }
            }
        } else if d.device_id == PCH {
            r.state(PCH).check_pch_reuse()?;
        } else {
            r.state(d.device_id).check()?;
        }
        let mac = intel_lan::station(r.read(RAL), r.read(RAH))?;
        let rx = Ring::allocate(false).ok_or("RX allocation failed")?;
        let tx = Ring::allocate(true).ok_or("TX allocation failed")?;
        Ok(Controller {
            regs: r,
            device: d,
            mac,
            rx,
            tx,
            discarding: false,
            rx_includes_fcs: false,
            dropped: 0,
            busy: 0,
            ready: false,
        })
    })();
    let mut port = match prepared {
        Ok(port) => port,
        Err(e) => {
            set_command(command);
            return Err(e);
        }
    };
    let mut pch_io = PchIo {
        regs: r,
        deadline: crate::timer::deadline_ms(100),
    };
    let reuse = if d.device_id == PCH {
        match pch_reuse::prepare(&mut pch_io) {
            Ok(plan) => Some(plan),
            Err(error) => {
                set_command(command);
                return Err(error);
            }
        }
    } else {
        None
    };
    if d.device_id == PCIE {
        // Drain outstanding firmware requests before replacing queue addresses.
        let ctrl = r.read(CTRL);
        r.write(CTRL, ctrl | GIO_DISABLE);
        let mut timeout = crate::timer::deadline_ms(100);
        while r.read(STATUS) & (1 << 19) != 0 {
            if timeout.expired() {
                r.write(CTRL, ctrl);
                set_command(command);
                return Err("PCIe master drain timeout");
            }
        }
    }
    let mac = port.mac;
    // No fallible allocation or early return after exposing the rings.
    r.write(IMC, u32::MAX);
    if d.device_id == PCIE {
        r.write(CTRL_EXT, r.read(CTRL_EXT) | DRV_LOAD);
        r.write(MRQC, 0);
        r.write(RFCTL, r.read(RFCTL) & !(1 << 15)); // 16-byte legacy RX
        for queue in [0, 0x100] {
            r.write(TX + queue + DCTL, 0x0101011f);
        }
        r.write(RX + DCTL, 0x0101011f);
    }
    fence(Ordering::Release);
    port.rx.publish(r, RX);
    port.tx.publish(r, TX);
    if let Some(plan) = reuse {
        port.rx_includes_fcs = plan.rx_includes_fcs;
        set_command(command | 6);
        // Both initialized DMA rings are now visible. Any failure from this
        // point retains them in PORT until reboot, including failed enable.
        plan.enable_after_publish(&mut pch_io);
    } else {
        r.write(TIPG, 8 | (8 << 10) | (6 << 20));
        r.write(CTRL, (r.read(CTRL) & !GIO_DISABLE) | SLU);
        set_command(command | 6);
        r.write(TCTL, 2 | 8 | (15 << 4) | (64 << 12) | (1 << 24));
        r.write(RCTL, 2 | (1 << 15) | (1 << 26)); // enable, broadcasts, strip FCS
    }
    r.write(RX + TAIL, COUNT as u32 - 1);
    let ready = intel_lan::host_ready(
        pci_command(d), r.read(CTRL), r.read(STATUS), r.read(RCTL), r.read(TCTL),
    );
    port.ready = ready;
    *PORT.lock() = Some(port);
    if !ready {
        return Err("enable failed, rings retained until reboot");
    }
    Ok(mac)
}

pub fn init() {
    if let Some(d) = pci::find_device_by_id(0x8086, LEGACY) {
        match start(d) {
            Ok(_) => crate::println!("[e1000] Driver initialized successfully"),
            Err(e) => crate::println!("[e1000] initialization failed: {e}"),
        }
    }
}
pub fn start_pcie() -> Result<[u8; 6], &'static str> {
    let ports = pci::find_all_devices_by_class(2, 0);
    let mut supported = ports
        .iter()
        .filter(|d| d.vendor_id == 0x8086 && matches!(d.device_id, PCIE | PCH));
    let d = *supported.next().ok_or("no 82574L or I218-V detected")?;
    if supported.next().is_some() {
        return Err("ambiguous PCIe adapter");
    }
    start(d)
}
pub fn get_mac() -> Option<[u8; 6]> {
    PORT.lock().as_ref().filter(|p| p.ready).map(|p| p.mac)
}
pub fn link() -> Option<&'static str> {
    PORT.lock()
        .as_ref()
        .map(|p| intel_lan::link(p.regs.read(STATUS)))
}

pub fn send_packet(data: &[u8]) -> bool {
    if !(14..=1514).contains(&data.len()) {
        return false;
    }
    let mut guard = PORT.lock();
    let Some(c) = guard.as_mut().filter(|p| p.ready) else {
        return false;
    };
    let tx = &mut c.tx;
    let d = tx.descriptor(tx.next);
    let next = (tx.next + 1) % COUNT;
    unsafe {
        if read_volatile(&raw const (*d).status) & 1 == 0
            || read_volatile(&raw const (*tx.descriptor(next)).status) & 1 == 0
        {
            c.busy += 1;
            return false;
        }
        fence(Ordering::Acquire);
        core::ptr::copy_nonoverlapping(
            data.as_ptr(),
            tx.data.as_mut_ptr().add(tx.next * SIZE),
            data.len(),
        );
        (*d).length = data.len() as u16;
        write_volatile(&raw mut (*d).status, 0);
    }
    fence(Ordering::Release);
    tx.next = next;
    c.regs.write(TX + TAIL, next as u32);
    true
}

pub fn recv_packet(buf: &mut [u8]) -> Option<usize> {
    let mut guard = PORT.lock();
    let c = guard.as_mut().filter(|p| p.ready)?;
    let rx = &mut c.rx;
    for _ in 0..COUNT {
        let d = rx.descriptor(rx.next);
        unsafe {
            let status = read_volatile(&raw const (*d).status);
            if status & 1 == 0 {
                return None;
            }
            fence(Ordering::Acquire);
            let reported = read_volatile(&raw const (*d).length) as usize;
            let frame_len = intel_lan::received_frame_len(reported, c.rx_includes_fcs, buf.len());
            let len = frame_len.unwrap_or(0);
            let errors = read_volatile(&raw const (*d).errors);
            let valid =
                !c.discarding && status & 2 != 0 && errors & 0x97 == 0 && frame_len.is_some();
            c.discarding = status & 2 == 0;
            if valid {
                core::ptr::copy_nonoverlapping(
                    rx.data.as_ptr().add(rx.next * SIZE),
                    buf.as_mut_ptr(),
                    len,
                );
            }
            write_volatile(&raw mut (*d).status, 0);
            fence(Ordering::Release);
            c.regs.write(RX + TAIL, rx.next as u32);
            rx.next = (rx.next + 1) % COUNT;
            if valid {
                return Some(len);
            }
            c.dropped += 1;
        }
    }
    None
}

pub fn diagnostic(d: PciDevice) -> alloc::string::String {
    use alloc::format;
    use core::fmt::Write;
    let cmd = pci_command(d);
    let mut out = format!(
        "  {} BAR0={:#x} PCI_CMD={cmd:#06x} ",
        intel_lan::name(d.device_id).unwrap_or("?"),
        d.bar0_phys()
    );
    if !d0(d) {
        out.push_str("D0 unconfirmed\n");
        return out;
    }
    if cmd == 0xffff || cmd & 2 == 0 {
        out.push_str("MMIO disabled\n");
        return out;
    }
    let Ok(r) = Registers::mapped(d) else {
        out.push_str("unmapped\n");
        return out;
    };
    let state = r.state(d.device_id);
    let _ = writeln!(
        out,
        "link={} STATUS={:08x}",
        intel_lan::link(state.status),
        state.status
    );
    let _ = writeln!(
        out,
        "  CTRL={:08x} EXT={:08x} FWSM={:08x} RCTL={:08x} TCTL={:08x}",
        state.ctrl, state.ext, state.fwsm, state.rx, state.tx
    );
    if d.device_id == PCH {
        let _ = writeln!(
            out,
            "  DRV_LOAD={} FW_VALID={} FW_MODE={} PHY_RESET_ALLOWED={}",
            state.driver_loaded(),
            state.firmware_valid(),
            state.firmware_mode(),
            state.phy_reset_allowed()
        );
        let _ = writeln!(
            out,
            "  queues RX0={} TX0={} RX1_LEN={} TX1_LEN={}",
            state.rx & 2 != 0,
            state.tx & 2 != 0,
            state.rx1_len,
            state.tx1_len
        );
    }
    let active = PORT
        .lock()
        .as_ref()
        .filter(|p| p.device.bus == d.bus && p.device.dev == d.dev && p.device.func == d.func)
        .map(|p| (p.ready, p.dropped, p.busy));
    if let Some((ready, dropped, busy)) = active {
        let _ = writeln!(
            out,
            "  ready={ready} RX h/t={}/{} dropped={dropped} TX h/t={}/{} busy={busy}",
            r.read(RX + HEAD),
            r.read(RX + TAIL),
            r.read(TX + HEAD),
            r.read(TX + TAIL)
        );
    } else if d.device_id != LEGACY {
        let admission = if d.device_id == PCH {
            state.check_pch_reuse()
        } else {
            state.check()
        };
        let msg = admission
            .and_then(|_| intel_lan::station(r.read(RAL), r.read(RAH)))
            .err()
            .unwrap_or("idle");
        let _ = writeln!(out, "  handoff: {msg}");
    }
    out
}

pub fn manual_port() -> bool {
    PORT.lock()
        .as_ref()
        .is_some_and(|p| p.device.device_id != LEGACY)
}
