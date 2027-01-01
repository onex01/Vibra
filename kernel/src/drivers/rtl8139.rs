// RTL8139 — драйвер сети Realtek Ethernet.
//
// RTL8139 — сетевой контроллер Realtek (PCI vendor 0x10EC, device 0x8139).
// Использует I/O порты через BAR0.
// Простой и надёжный контроллер, широко распространён.
//
// Регистры (смещения от I/O base):
//   MAC0     (0x00) — MAC адрес (6 байт)
//   MAR0     (0x08) — Multicast Address Register
//   RBSTART  (0x30) — RX Buffer Starting Address
//   CMD      (0x37) — Command Register
//   CAPR     (0x38) — Current Address of Packet Read
//   CBR      (0x3A) — Current Buffer Read
//   ISR      (0x3E) — Interrupt Status Register
//   RCR      (0x44) — Receive Configuration Register
//   TCR      (0x40) — Transmit Configuration Register
//   TXADDR0  (0x20) — Transmit Buffer Address (4 порта)
//   TXSTATUS0 (0x10) — Transmit Status of Descriptor 0
//   TSAD0    (0x10) — Transmit Status of Address

use crate::{println, memory::dma::DmaBuffer};
use spin::Mutex;
use core::sync::atomic::{AtomicBool, Ordering};

// RTL8139 регистры
const RTL_MAC0: u16 = 0x00;
const RTL_CMD: u16 = 0x37;
const RTL_RBSTART: u16 = 0x30;
const RTL_CAPR: u16 = 0x38;
const RTL_CBR: u16 = 0x3A;
const RTL_ISR: u16 = 0x3E;
const RTL_RCR: u16 = 0x44;
const RTL_TCR: u16 = 0x40;
const RTL_TXADDR0: u16 = 0x20;
const RTL_TXSTATUS0: u16 = 0x10;

// CMD биты
const CMD_RESET: u8 = 0x10;     // Software Reset
const CMD_RX_EN: u8 = 0x08;     // Receiver Enable
const CMD_TX_EN: u8 = 0x04;     // Transmitter Enable
const CMD_RXBUF_EMPTY: u8 = 0x01; // Rx Buffer Empty

// Physical MAC + broadcast, contiguous overflow area, 16 KiB ring.
const RCR_CONFIG: u32 = 0x02 | 0x08 | (1 << 7) | (7 << 8) | (1 << 11) | (7 << 13);
const TCR_IFG: u32 = (3 << 24) | (6 << 8);
const RX_RING: usize = 16384;
const RX_BUFFER_SIZE: usize = RX_RING + 1536;

// TX буферы: 4 порта по 1536 байт
const TX_BUFFER_SIZE: usize = 1536;
const TX_PORT_COUNT: usize = 4;

#[inline]
unsafe fn rtl_inb(port: u16) -> u8 {
    let val: u8;
    core::arch::asm!("in al, dx", out("al") val, in("dx") port, options(nomem, nostack, preserves_flags));
    val
}

#[inline]
unsafe fn rtl_outb(port: u16, val: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

#[inline]
unsafe fn rtl_inw(port: u16) -> u16 {
    let val: u16;
    core::arch::asm!("in ax, dx", out("ax") val, in("dx") port, options(nomem, nostack, preserves_flags));
    val
}

#[inline]
unsafe fn rtl_outw(port: u16, val: u16) {
    core::arch::asm!("out dx, ax", in("dx") port, in("ax") val, options(nomem, nostack, preserves_flags));
}

#[inline]
unsafe fn rtl_inl(port: u16) -> u32 {
    let val: u32;
    core::arch::asm!("in eax, dx", out("eax") val, in("dx") port, options(nomem, nostack, preserves_flags));
    val
}

#[inline]
unsafe fn rtl_outl(port: u16, val: u32) {
    core::arch::asm!("out dx, eax", in("dx") port, in("eax") val, options(nomem, nostack, preserves_flags));
}

fn dma32(size: usize) -> Option<DmaBuffer> {
    let buf = DmaBuffer::allocate(size)?;
    (buf.physical_address().checked_add(size - 1)? <= u32::MAX as usize).then_some(buf)
}

pub struct Rtl8139Controller {
    io_base: u16,
    mac: [u8; 6],
    rx_buffer: DmaBuffer,
    rx_pos: usize,
    tx_buffers: DmaBuffer,
    tx_cur_port: usize,
}

// Permanent controller, all CPU access serialized by RTL8139_CONTROLLER.
unsafe impl Send for Rtl8139Controller {}

impl Rtl8139Controller {
    /// Программный сброс
    unsafe fn reset(&self) -> bool {
        rtl_outb(self.io_base + RTL_CMD, CMD_RESET);

        // Ждём завершения сброса
        let mut timeout = 10_000_000u32;
        while rtl_inb(self.io_base + RTL_CMD) & CMD_RESET != 0 && timeout > 0 {
            timeout -= 1;
        }
        if timeout == 0 {
            println!("[RTL8139] reset timed out");
            return false;
        }
        true
    }

    /// Прочитать MAC адрес из регистра
    unsafe fn read_mac(&mut self) {
        for i in 0..6 {
            self.mac[i] = rtl_inb(self.io_base + RTL_MAC0 + i as u16);
        }
    }

    unsafe fn enable(&self) {
        rtl_outl(self.io_base + RTL_RBSTART, self.rx_buffer.physical_address() as u32);
        for i in 0..TX_PORT_COUNT {
            let addr = self.tx_buffers.physical_address() + i * TX_BUFFER_SIZE;
            rtl_outl(self.io_base + RTL_TXADDR0 + i as u16 * 4, addr as u32);
        }
        rtl_outb(self.io_base + RTL_CMD, CMD_RX_EN | CMD_TX_EN);
        rtl_outl(self.io_base + RTL_RCR, RCR_CONFIG);
        rtl_outl(self.io_base + RTL_TCR, TCR_IFG);
    }
}

/// Глобальный RTL8139 контроллер
static RTL8139_CONTROLLER: Mutex<Option<Rtl8139Controller>> = Mutex::new(None);
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Инициализация RTL8139 драйвера
pub fn init() {
    if INITIALIZED.load(Ordering::Relaxed) {
        return;
    }

    println!("[RTL8139] Searching for Realtek RTL8139 controller...");

    // Ищем RTL8139 через PCI (vendor 0x10EC, device 0x8139)
    let rtl_device = match super::pci::find_device_by_id(0x10EC, 0x8139) {
        Some(d) => d,
        None => {
            println!("[RTL8139] Realtek RTL8139 controller not found");
            return;
        }
    };

    println!("[RTL8139] Found PCI controller [{:02X}:{:02X}.{}]",
        rtl_device.bus, rtl_device.dev, rtl_device.func);

    // Включаем Bus Master и I/O Space
    unsafe {
        super::pci::enable_io_bus_master(rtl_device.bus, rtl_device.dev, rtl_device.func);
    }

    // BAR0 — I/O порты (RTL8139 использует I/O BAR)
    if !rtl_device.is_io_bar(0) {
        println!("[RTL8139] ERROR: BAR0 is not an I/O BAR");
        return;
    }

    let io_base = rtl_device.bar0 as u16 & 0xFFFC;
    if io_base == 0 {
        println!("[RTL8139] ERROR: BAR0 is zero; controller is not configured");
        return;
    }

    println!("[RTL8139] I/O base: {:#x}", io_base);

    let (Some(rx_buffer), Some(tx_buffers)) = (dma32(RX_BUFFER_SIZE), dma32(TX_BUFFER_SIZE * TX_PORT_COUNT)) else {
        println!("[RTL8139] DMA32 allocation failed");
        return;
    };
    let mut controller = Rtl8139Controller {
        io_base, mac: [0; 6], rx_buffer, tx_buffers, rx_pos: 0, tx_cur_port: 0,
    };
    unsafe {
        if !controller.reset() { return; }
        println!("[RTL8139] Controller reset");

        // Читаем MAC
        controller.read_mac();
        println!("[RTL8139] MAC: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            controller.mac[0], controller.mac[1], controller.mac[2],
            controller.mac[3], controller.mac[4], controller.mac[5]);

        controller.enable();
        println!("[RTL8139] RX/TX enabled");
    }

    println!("[RTL8139] Driver initialized successfully");

    *RTL8139_CONTROLLER.lock() = Some(controller);
    INITIALIZED.store(true, Ordering::Relaxed);
}

/// Получить MAC адрес
pub fn get_mac() -> Option<[u8; 6]> {
    let ctrl = RTL8139_CONTROLLER.lock();
    ctrl.as_ref().map(|c| c.mac)
}

/// Отправить Ethernet кадр
pub fn send_packet(data: &[u8]) -> bool {
    let mut ctrl_guard = RTL8139_CONTROLLER.lock();
    let ctrl = match ctrl_guard.as_mut() {
        Some(c) => c,
        None => return false,
    };

    unsafe {
        let port = ctrl.tx_cur_port;
        let status = ctrl.io_base + RTL_TXSTATUS0 + (port as u16) * 4;
        if data.len() > TX_BUFFER_SIZE || rtl_inl(status) & (1 << 13) == 0 { return false; }
        let dst = ctrl.tx_buffers.as_mut_ptr().add(port * TX_BUFFER_SIZE);
        core::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        let len = data.len().max(60);
        core::ptr::write_bytes(dst.add(data.len()), 0, len - data.len());
        core::sync::atomic::fence(Ordering::Release);
        // Clear host ownership to start DMA.
        rtl_outl(status, len as u32);

        // Переключаемся на следующий порт
        ctrl.tx_cur_port = (ctrl.tx_cur_port + 1) % TX_PORT_COUNT;
    }

    true
}

/// Принять Ethernet кадр
pub fn recv_packet(buf: &mut [u8]) -> Option<usize> {
    let mut ctrl_guard = RTL8139_CONTROLLER.lock();
    let ctrl = match ctrl_guard.as_mut() {
        Some(c) => c,
        None => return None,
    };

    unsafe {
        if rtl_inb(ctrl.io_base + RTL_CMD) & CMD_RXBUF_EMPTY != 0 { return None; }
        let hdr = ctrl.rx_buffer.as_ptr().add(ctrl.rx_pos).cast::<u32>().read_volatile();
        let len = (hdr >> 16) as usize;
        if !(4..=1522).contains(&len) { return None; }
        core::sync::atomic::fence(Ordering::Acquire);
        let valid = hdr & 1 != 0 && len - 4 <= buf.len();
        if valid {
            core::ptr::copy_nonoverlapping(ctrl.rx_buffer.as_ptr().add(ctrl.rx_pos + 4), buf.as_mut_ptr(), len - 4);
        }
        ctrl.rx_pos = ((ctrl.rx_pos + 4 + len + 3) & !3) % RX_RING;
        core::sync::atomic::fence(Ordering::SeqCst);
        rtl_outw(ctrl.io_base + RTL_CAPR, (ctrl.rx_pos as u16).wrapping_sub(16));
        valid.then_some(len - 4)
    }
}
