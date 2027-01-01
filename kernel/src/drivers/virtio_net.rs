//! Polling virtio-net legacy PCI transport. Split RX/TX queues, no offloads.
//! Published DMA stays owned for the life of the kernel, including faults.
use super::{
    pci,
    virtio_net_protocol::{self as protocol, Layout, BUFFER, HEADER, MAX_FRAME},
};
use crate::memory::dma::DmaBuffer;
use alloc::{format, string::String, vec, vec::Vec};
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const STATUS: u16 = 18;
const FAILED: u8 = 128;
const DRIVER_OK: u8 = 4;
const MAC_FEATURE: u32 = 1 << 5;
const LINK_FEATURE: u32 = 1 << 16;

unsafe fn read8(port: u16) -> u8 {
    let v;
    core::arch::asm!("in al, dx",out("al")v,in("dx")port,options(nomem,nostack,preserves_flags));
    v
}
unsafe fn read16(port: u16) -> u16 {
    let v;
    core::arch::asm!("in ax, dx",out("ax")v,in("dx")port,options(nomem,nostack,preserves_flags));
    v
}
unsafe fn read32(port: u16) -> u32 {
    let v;
    core::arch::asm!("in eax, dx",out("eax")v,in("dx")port,options(nomem,nostack,preserves_flags));
    v
}
unsafe fn write8(port: u16, v: u8) {
    core::arch::asm!("out dx, al",in("al")v,in("dx")port,options(nomem,nostack,preserves_flags));
}
unsafe fn write16(port: u16, v: u16) {
    core::arch::asm!("out dx, ax",in("ax")v,in("dx")port,options(nomem,nostack,preserves_flags));
}
unsafe fn write32(port: u16, v: u32) {
    core::arch::asm!("out dx, eax",in("eax")v,in("dx")port,options(nomem,nostack,preserves_flags));
}

struct Queue {
    layout: Layout,
    ring: DmaBuffer,
    buffers: DmaBuffer,
    owned: Vec<bool>,
    available: u16,
    consumed: u16,
}
unsafe impl Send for Queue {}
impl Queue {
    fn new(n: usize) -> Option<Self> {
        let layout = Layout::new(n)?;
        let ring = DmaBuffer::allocate(layout.size)?;
        // Legacy queue PFN is32 bits. Do not truncate the physical address.
        if ring.physical_address() & 4095 != 0 || ring.physical_address() >> 12 > u32::MAX as usize
        {
            return None;
        }
        let buffers = DmaBuffer::allocate(n.checked_mul(BUFFER)?)?;
        Some(Self {
            layout,
            ring,
            buffers,
            owned: vec![false; n],
            available: 0,
            consumed: 0,
        })
    }
    fn pointer(&self) -> *mut u8 {
        self.ring.as_ptr() as *mut u8
    }
    fn load16(&self, offset: usize) -> u16 {
        unsafe { ptr::read_volatile(self.pointer().add(offset).cast()) }
    }
    fn load32(&self, offset: usize) -> u32 {
        unsafe { ptr::read_volatile(self.pointer().add(offset).cast()) }
    }
    fn store16(&self, offset: usize, value: u16) {
        unsafe { ptr::write_volatile(self.pointer().add(offset).cast(), value) }
    }
    fn descriptor(&self, id: usize, len: usize, writable: bool) {
        let p = unsafe { self.pointer().add(16 * id) };
        unsafe {
            ptr::write_volatile(
                p.cast::<u64>(),
                (self.buffers.physical_address() + id * BUFFER) as u64,
            );
            ptr::write_volatile(p.add(8).cast::<u32>(), len as u32);
            ptr::write_volatile(p.add(12).cast::<u16>(), if writable { 2 } else { 0 });
            ptr::write_volatile(p.add(14).cast::<u16>(), 0);
        }
    }
    fn publish(&mut self, id: usize) {
        let offset = self.layout.avail + 4 + 2 * self.layout.slot(self.available);
        self.store16(offset, id as u16);
        self.available = self.available.wrapping_add(1);
        self.owned[id] = true;
        fence(Ordering::Release);
        self.store16(self.layout.avail + 2, self.available);
        fence(Ordering::SeqCst);
    }
    fn complete(&mut self) -> Result<Option<(usize, u32)>, ()> {
        let device = self.load16(self.layout.used + 2);
        let pending = self.layout.pending(device, self.consumed).ok_or(())?;
        if pending == 0 {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        let offset = self.layout.used + 4 + 8 * self.layout.slot(self.consumed);
        let id = self.load32(offset) as usize;
        let len = self.load32(offset + 4);
        if id >= self.layout.count || !self.owned[id] {
            return Err(());
        }
        self.owned[id] = false;
        self.consumed = self.consumed.wrapping_add(1);
        Ok(Some((id, len)))
    }
    fn buffer(&self, id: usize) -> *mut u8 {
        unsafe { (self.buffers.as_ptr() as *mut u8).add(id * BUFFER) }
    }
}

struct Controller {
    base: u16,
    mac: [u8; 6],
    features: u32,
    rx: Queue,
    tx: Queue,
    failed: bool,
    rx_packets: u64,
    tx_packets: u64,
    dropped: u64,
}
unsafe impl Send for Controller {}
impl Controller {
    fn fail(&mut self) {
        self.failed = true;
        unsafe {
            write8(self.base + STATUS, FAILED);
            write8(self.base + STATUS, 0);
        }
        // Do not free DMA after a bad completion or unconfirmed reset.
    }
    fn reap_tx(&mut self) -> bool {
        loop {
            match self.tx.complete() {
                Ok(Some(_)) => {}
                Ok(None) => return true,
                Err(()) => {
                    self.fail();
                    return false;
                }
            }
        }
    }
}
static CONTROLLER: Mutex<Option<Controller>> = Mutex::new(None);

pub fn init() {
    if CONTROLLER.lock().is_some() {
        return;
    }
    let Some(device) = pci::find_device_by_id(0x1af4, 0x1000) else {
        return;
    };
    if device.header_type & 0x7f != 0
        || device.bar0 & 1 == 0
        || device.bar0 & !3 == 0
        || device.bar0 & !3 > u16::MAX as u32 - 31
    {
        crate::println!("[virtio-net] legacy I/O BAR unavailable");
        return;
    }
    let base = (device.bar0 & !3) as u16;
    // MSI-X changes the legacy device-config offset. Decline active MSI-X.
    let mut cap = unsafe { pci::pci_read_u8_config(device.bus, device.dev, device.func, 0x34) };
    for _ in 0..48 {
        if !(0x40..=0xfc).contains(&cap) || cap & 3 != 0 {
            break;
        }
        let id = unsafe { pci::pci_read_u8_config(device.bus, device.dev, device.func, cap) };
        if id == 0x11 {
            let ctrl =
                unsafe { pci::pci_read_u16_config(device.bus, device.dev, device.func, cap + 2) };
            if ctrl & 0x8000 != 0 {
                crate::println!("[virtio-net] active MSI-X unsupported");
                return;
            }
        }
        cap = unsafe { pci::pci_read_u8_config(device.bus, device.dev, device.func, cap + 1) };
    }
    unsafe {
        pci::enable_io_bus_master(device.bus, device.dev, device.func);
        write8(base + STATUS, 0);
    }
    let mut reset = false;
    for _ in 0..10000 {
        if unsafe { read8(base + STATUS) } == 0 {
            reset = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !reset {
        crate::println!("[virtio-net] reset timeout");
        return;
    }
    unsafe {
        write8(base + STATUS, 1);
        write8(base + STATUS, 3);
    }
    let offered = unsafe { read32(base) };
    if offered == u32::MAX || offered & MAC_FEATURE == 0 {
        unsafe {
            write8(base + STATUS, FAILED);
        }
        return;
    }
    let features = offered & (MAC_FEATURE | LINK_FEATURE);
    unsafe {
        write32(base + 4, features);
    }
    let mut mac = [0; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = unsafe { read8(base + 20 + i as u16) };
    }
    if !protocol::valid_mac(mac) {
        unsafe {
            write8(base + STATUS, FAILED);
        }
        return;
    }
    let allocate = |index| -> Option<Queue> {
        unsafe {
            write16(base + 14, index);
        }
        let pfn = unsafe { read32(base + 8) };
        let n = unsafe { read16(base + 12) } as usize;
        crate::println!("[virtio-net] queue {} size={} existing_pfn={:#x}", index, n, pfn);
        if pfn != 0 {
            return None;
        }
        Queue::new(n)
    };
    let (Some(mut rx), Some(tx)) = (allocate(0), allocate(1)) else {
        unsafe {
            write8(base + STATUS, FAILED);
        }
        crate::println!("[virtio-net] queue allocation/geometry refused");
        return;
    };
    rx.store16(rx.layout.avail, 1);
    tx.store16(tx.layout.avail, 1);
    for id in 0..rx.layout.count {
        rx.descriptor(id, BUFFER, true);
        rx.publish(id);
    }
    let mut controller = Controller {
        base,
        mac,
        features,
        rx,
        tx,
        failed: false,
        rx_packets: 0,
        tx_packets: 0,
        dropped: 0,
    };
    // From this point DMA is published. Retain the controller even on faults.
    unsafe {
        write16(base + 14, 0);
        write32(
            base + 8,
            (controller.rx.ring.physical_address() >> 12) as u32,
        );
        write16(base + 14, 1);
        write32(
            base + 8,
            (controller.tx.ring.physical_address() >> 12) as u32,
        );
        fence(Ordering::SeqCst);
        write8(base + STATUS, 3 | DRIVER_OK);
        if read8(base + STATUS) & (DRIVER_OK | FAILED) != DRIVER_OK {
            controller.fail();
        } else {
            write16(base + 16, 0);
        }
    }
    let ready = !controller.failed;
    *CONTROLLER.lock() = Some(controller);
    if ready {
        crate::println!(
            "[virtio-net] RX/TX ready {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );
    }
}
pub fn get_mac() -> Option<[u8; 6]> {
    CONTROLLER
        .lock()
        .as_ref()
        .filter(|c| !c.failed)
        .map(|c| c.mac)
}
pub fn link() -> Option<&'static str> {
    CONTROLLER.lock().as_ref().map(|c| {
        if c.failed {
            "failed"
        } else if c.features & LINK_FEATURE == 0 {
            "unknown"
        } else if unsafe { read16(c.base + 26) } & 1 != 0 {
            "up"
        } else {
            "down"
        }
    })
}
pub fn send_packet(data: &[u8]) -> bool {
    if !(14..=MAX_FRAME).contains(&data.len()) {
        return false;
    }
    let mut guard = CONTROLLER.lock();
    let Some(c) = guard.as_mut().filter(|c| !c.failed) else {
        return false;
    };
    if !c.reap_tx() {
        return false;
    }
    let Some(id) = c.tx.owned.iter().position(|owned| !*owned) else {
        return false;
    };
    unsafe {
        ptr::write_bytes(c.tx.buffer(id), 0, HEADER);
        ptr::copy_nonoverlapping(data.as_ptr(), c.tx.buffer(id).add(HEADER), data.len());
    }
    c.tx.descriptor(id, HEADER + data.len(), false);
    c.tx.publish(id);
    unsafe {
        write16(c.base + 16, 1);
    }
    c.tx_packets = c.tx_packets.saturating_add(1);
    true
}
pub fn recv_packet(out: &mut [u8]) -> Option<usize> {
    let mut guard = CONTROLLER.lock();
    let c = guard.as_mut().filter(|c| !c.failed)?;
    if !c.reap_tx() {
        return None;
    }
    // At most one full ring per poll, including rejected frames.
    for _ in 0..c.rx.layout.count {
        let (id, used) = match c.rx.complete() {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(()) => {
                c.fail();
                return None;
            }
        };
        let header = unsafe { core::slice::from_raw_parts(c.rx.buffer(id), HEADER) };
        let len = protocol::rx_length(used, header, out.len());
        if let Some(len) = len {
            unsafe {
                ptr::copy_nonoverlapping(c.rx.buffer(id).add(HEADER), out.as_mut_ptr(), len);
            }
        } else {
            c.dropped = c.dropped.saturating_add(1);
        }
        c.rx.descriptor(id, BUFFER, true);
        c.rx.publish(id);
        unsafe {
            write16(c.base + 16, 0);
        }
        if let Some(len) = len {
            c.rx_packets = c.rx_packets.saturating_add(1);
            return Some(len);
        }
    }
    None
}
pub fn diagnostic() -> String {
    let guard = CONTROLLER.lock();
    let Some(c) = guard.as_ref() else {
        return String::from("virtio-net legacy inactive\n");
    };
    format!(
        "virtio-net legacy IO={:#x} status={} RXq={} TXq={} RX={} TX={} dropped={}\n",
        c.base,
        if c.failed { "failed" } else { "ready" },
        c.rx.layout.count,
        c.tx.layout.count,
        c.rx_packets,
        c.tx_packets,
        c.dropped
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn used(q: &Queue, index: u16, id: u32, length: u32) {
        let offset = q.layout.used + 4 + 8 * q.layout.slot(index);
        unsafe {
            ptr::write_volatile(q.pointer().add(offset).cast::<u32>(), id);
            ptr::write_volatile(q.pointer().add(offset + 4).cast::<u32>(), length);
        }
        q.store16(q.layout.used + 2, index.wrapping_add(1));
    }
    #[test]
    fn descriptors_publish_and_ownership_returns_only_after_used() {
        let mut q = Queue::new(8).unwrap();
        q.descriptor(3, 100, true);
        assert_eq!(
            q.load32(16 * 3),
            (q.buffers.physical_address() + 3 * BUFFER) as u32
        );
        assert_eq!(q.load32(16 * 3 + 8), 100);
        assert_eq!(q.load16(16 * 3 + 12), 2);
        q.publish(3);
        assert!(q.owned[3]);
        assert_eq!(q.load16(q.layout.avail + 2), 1);
        assert_eq!(q.load16(q.layout.avail + 4), 3);
        assert_eq!(q.complete(), Ok(None));
        used(&q, 0, 3, 100);
        assert_eq!(q.complete(), Ok(Some((3, 100))));
        assert!(!q.owned[3]);
        assert_eq!(q.complete(), Ok(None));
    }
    #[test]
    fn invalid_and_duplicate_used_ids_never_index_dma() {
        for id in [0, 8, u32::MAX] {
            let mut q = Queue::new(8).unwrap();
            used(&q, 0, id, 24);
            assert_eq!(q.complete(), Err(()));
        }
        let mut q = Queue::new(8).unwrap();
        q.publish(2);
        used(&q, 0, 2, 24);
        assert!(q.complete().unwrap().is_some());
        used(&q, 1, 2, 24);
        assert_eq!(q.complete(), Err(()));
    }
    #[test]
    fn ring_indices_wrap_and_device_overruns_fail() {
        let mut q = Queue::new(8).unwrap();
        q.available = u16::MAX;
        q.consumed = u16::MAX;
        q.store16(q.layout.used + 2, u16::MAX);
        q.publish(7);
        assert_eq!(q.available, 0);
        assert_eq!(q.load16(q.layout.avail + 4 + 2 * 7), 7);
        used(&q, u16::MAX, 7, 99);
        assert_eq!(q.complete(), Ok(Some((7, 99))));
        assert_eq!(q.consumed, 0);
        q.store16(q.layout.used + 2, 9);
        assert_eq!(q.complete(), Err(()));
    }
}
