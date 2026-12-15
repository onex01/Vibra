// NVMe (Non-Volatile Memory Express) — драйвер SSD дисков.
//
// NVMe — высокопроизводительный интерфейс для SSD накопителей.
// Использует PCI class 0x01, subclass 0x08.
// BAR0 содержит MMIO регистры контроллера.
// Команды отправляются через Admin Queue и I/O Queue.
//
// Регистры (смещения от BAR0):
//   CAP  (0x00) — Capabilities
//   VS   (0x08) — Version
//   CC   (0x14) — Controller Configuration
//   CSTS (0x1C) — Controller Status
//   AQA  (0x24) — Admin Queue Attributes
//   ASQ  (0x28) — Admin Submission Queue Base Address
//   ACQ  (0x30) — Admin Completion Queue Base Address

use crate::println;
use spin::Once;
use core::sync::atomic::{AtomicU64, Ordering};
use super::nvme_protocol::{namespace_geometry, prp_transfer_fits, PRP_PAGE};
use crate::fs::vfs::FsError;
use crate::fs::disk::DiskIo;
use crate::fs::slot::IoSlot;
use crate::memory::{dma::DmaBuffer, paging};

// NVMe регистры (смещения от BAR0)
const NVME_REG_CAP: u64 = 0x00;
const NVME_REG_VS: u64 = 0x08;
const NVME_REG_CC: u64 = 0x14;
const NVME_REG_CSTS: u64 = 0x1C;
const NVME_REG_AQA: u64 = 0x24;
const NVME_REG_ASQ: u64 = 0x28;
const NVME_REG_ACQ: u64 = 0x30;

// CC (Controller Configuration) биты
const CC_EN: u32 = 1;           // Enable
const CC_CSS_NVM: u32 = 0 << 4; // Command Set Selected: NVM
const CC_MPS_4K: u32 = 0 << 7;  // Memory Page Size: 4K (0 = 4K)
const CC_AMS_RR: u32 = 0 << 11; // Arbitration: Round Robin
const CC_SHN_NONE: u32 = 0 << 14; // Shutdown Notification: none
const CC_IOSQES: u32 = 6 << 16;  // I/O Queue Entry Size: 2^6 = 64
const CC_IOCQES: u32 = 4 << 20;  // I/O Completion Queue Entry Size: 2^4 = 16

// CSTS (Controller Status) биты
const CSTS_RDY: u32 = 1;       // Ready
const CSTS_CFS: u32 = 1 << 1;  // Controller Fatal Status
const CSTS_SHST: u32 = 3 << 2; // Shutdown Status

// NVMe Submission Queue Entry (64 байта)
#[repr(C, packed)]
struct NvmeSubQueueEntry {
    opcode: u8,
    flags: u8,
    cid: u16,
    nsid: u32,
    _reserved: u64,
    mptr: u64,
    prp1: u64,
    prp2: u64,
    _reserved2: [u32; 6],
}

// NVMe Completion Queue Entry (16 байт)
#[repr(C, packed)]
struct NvmeCompQueueEntry {
    dw0: u32,     // Command Specific
    dw1: u32,     // Reserved
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    status: u16,  // Phase + Status
}

// NVMe Admin命令 opcodes
const NVME_ADMIN_IDENTIFY: u8 = 0x06;
const NVME_ADMIN_CREATE_IO_SQ: u8 = 0x01;
const NVME_ADMIN_CREATE_IO_CQ: u8 = 0x05;

// NVMe I/O命令 opcodes
const NVME_IO_READ: u8 = 0x02;
const NVME_IO_WRITE: u8 = 0x01;
const NVME_IO_FLUSH: u8 = 0x00;

// MMIO базовый адрес
static NVME_BASE: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn nvme_read32(offset: u64) -> u32 {
    let base = NVME_BASE.load(Ordering::Relaxed);
    core::ptr::read_volatile((base + offset) as *const u32)
}

#[inline]
unsafe fn nvme_write32(offset: u64, val: u32) {
    let base = NVME_BASE.load(Ordering::Relaxed);
    core::ptr::write_volatile((base + offset) as *mut u32, val);
}

#[inline]
unsafe fn nvme_read64(offset: u64) -> u64 {
    let base = NVME_BASE.load(Ordering::Relaxed);
    core::ptr::read_volatile((base + offset) as *const u64)
}

#[inline]
unsafe fn nvme_write64(offset: u64, val: u64) {
    let base = NVME_BASE.load(Ordering::Relaxed);
    core::ptr::write_volatile((base + offset) as *mut u64, val);
}

/// DMA-адрес буфера через таблицы страниц.
///
/// `virt - hhdm` верна только для HHDM-памяти. Очереди и буферы здесь
/// выделяются из heap (HHDM), но полагаться на это нельзя: при смене
/// аллокатора или маппинга PRP указывал бы в чужую физическую память.
/// Предел ожидания в циклах TSC: момент времени «сейчас + ms».
///
/// Счётчик итераций зависит от оптимизации: тот же цикл при opt-level 1
/// проходит в разы быстрее, и фиксированные 5 000 000 итераций превращаются
/// из ~150 мс в ~15 — команда падала по таймауту, хотя устройство просто не
/// успело ответить. Поэтому ждём по времени, а не по числу итераций.
fn wait_deadline_ms(ms: u64) -> u64 {
    // До инициализации таймера частоту TSC узнать негде: берём нижнюю оценку
    // 1 ГГц, тогда реальное ожидание будет только длиннее.
    let hz = crate::timer::tsc_hz().unwrap_or(1_000_000_000);
    let cycles = hz / 1000 * ms;
    unsafe { core::arch::x86_64::_rdtsc() }.wrapping_add(cycles)
}

#[inline]
fn wait_expired(deadline: u64) -> bool {
    unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(deadline) < (1u64 << 63)
}

fn dma_phys(virt: u64) -> Option<u64> {
    crate::memory::paging::dma_address(virt)
}

/// NVMe контроллер
#[cfg_attr(test, derive(Default))]
pub struct NvmeController {
    retired: bool,
    mmio_base: u64,
    doorbell_stride: u64,
    // Admin queues
    admin_sq: *mut NvmeSubQueueEntry,
    admin_cq: *mut NvmeCompQueueEntry,
    admin_sq_phys: u64,
    admin_cq_phys: u64,
    admin_sq_tail: u16,
    admin_cq_head: u16,
    admin_phase: bool,
    // I/O queues
    io_sq: *mut NvmeSubQueueEntry,
    io_cq: *mut NvmeCompQueueEntry,
    io_sq_phys: u64,
    io_cq_phys: u64,
    io_sq_tail: u16,
    io_cq_head: u16,
    io_phase: bool,
    // Информация о диске
    block_size: u32,
    total_blocks: u64,
    ns_id: u32,
    // Буфер для идентификации
    id_buf: *mut u8,
    id_buf_phys: u64,
    /// Identify Controller: модель и серийник для `disks`/`diag disk`.
    model: alloc::string::String,
    serial: alloc::string::String,
}

unsafe impl Send for NvmeController {}
unsafe impl Sync for NvmeController {}

impl NvmeController {
    /// Отправить команду в Admin Queue и дождаться ответа
    unsafe fn admin_submit(&mut self, cmd: &NvmeSubQueueEntry) -> Option<NvmeCompQueueEntry> {
        if self.retired { return None; }
        let slot = self.admin_sq_tail as usize;
        core::ptr::copy_nonoverlapping(
            cmd as *const _ as *const u8,
            self.admin_sq.add(slot) as *mut u8,
            core::mem::size_of::<NvmeSubQueueEntry>(),
        );

        self.admin_sq_tail = (self.admin_sq_tail + 1) % 64;
        let base = self.mmio_base;

        // Дверной звонок — записываем new tail в Admin SQ y_doorbell
        let tail_offset = 0x1000; // Admin SQ y_tail doorbell
        core::sync::atomic::fence(Ordering::SeqCst);
        core::ptr::write_volatile((base + tail_offset) as *mut u32, self.admin_sq_tail as u32);

        // Ждём completion: по времени (см. `wait_deadline_ms`).
        let deadline = wait_deadline_ms(2000);
        loop {
            let comp = self.admin_cq.add(self.admin_cq_head as usize);
            if core::ptr::addr_of!((*comp).status).read_volatile() & 1 == self.admin_phase as u16 {
                // Фаза совпала — команда завершена
                core::sync::atomic::fence(Ordering::SeqCst);
                let result = comp.read_volatile();
                self.admin_cq_head = (self.admin_cq_head + 1) % 64;
                if self.admin_cq_head == 0 {
                    self.admin_phase = !self.admin_phase;
                }

                // Дверной звонок — записываем new head в Admin CQ y_doorbell
                let head_offset = 0x1000 + self.doorbell_stride;
                core::ptr::write_volatile((base + head_offset) as *mut u32, self.admin_cq_head as u32);

                if result.cid == cmd.cid && result.sq_id == 0 { return Some(result); }
                break;
            }
            if wait_expired(deadline) {
                break;
            }
        }

        println!("[NVMe] Admin command timed out (opcode={:#x})", cmd.opcode);
        self.retired = true;
        None
    }

    /// Отправить I/O команду
    unsafe fn io_submit(&mut self, cmd: &NvmeSubQueueEntry) -> Option<NvmeCompQueueEntry> {
        if self.retired { return None; }
        let slot = self.io_sq_tail as usize;
        core::ptr::copy_nonoverlapping(
            cmd as *const _ as *const u8,
            self.io_sq.add(slot) as *mut u8,
            core::mem::size_of::<NvmeSubQueueEntry>(),
        );

        self.io_sq_tail = (self.io_sq_tail + 1) % 64;
        let base = self.mmio_base;

        // Дверной звонок — I/O SQ y_tail
        let tail_offset = 0x1000 + 2 * self.doorbell_stride;
        core::sync::atomic::fence(Ordering::SeqCst);
        core::ptr::write_volatile((base + tail_offset) as *mut u32, self.io_sq_tail as u32);

        // Ждём completion: по времени (см. `wait_deadline_ms`).
        let deadline = wait_deadline_ms(2000);
        loop {
            let comp = self.io_cq.add(self.io_cq_head as usize);
            if core::ptr::addr_of!((*comp).status).read_volatile() & 1 == self.io_phase as u16 {
                core::sync::atomic::fence(Ordering::SeqCst);
                let result = comp.read_volatile();
                self.io_cq_head = (self.io_cq_head + 1) % 64;
                if self.io_cq_head == 0 {
                    self.io_phase = !self.io_phase;
                }

                // Дверной звонок — I/O CQ y_head
                let head_offset = 0x1000 + 3 * self.doorbell_stride;
                core::ptr::write_volatile((base + head_offset) as *mut u32, self.io_cq_head as u32);

                if result.cid == cmd.cid && result.sq_id == 1 { return Some(result); }
                break;
            }
            if wait_expired(deadline) {
                break;
            }
        }

        println!("[NVMe] I/O command timed out (opcode={:#x})", cmd.opcode);
        self.retired = true;
        None
    }

    /// Выполнить команду Identify Controller
    unsafe fn identify_controller(&mut self) {
        // Буфер 4096 байт для ответа Identify
        let buf_layout = core::alloc::Layout::from_size_align(4096, 4096).unwrap();
        let buf = alloc::alloc::alloc_zeroed(buf_layout);
        if buf.is_null() {
            println!("[NVMe] Failed to allocate Identify buffer");
            return;
        }
        let Some(id_phys) = dma_phys(buf as u64) else {
            println!("[NVMe] Identify buffer is not DMA-addressable");
            alloc::alloc::dealloc(buf, buf_layout);
            return;
        };
        self.id_buf = buf;
        self.id_buf_phys = id_phys;

        let mut cmd = NvmeSubQueueEntry {
            opcode: NVME_ADMIN_IDENTIFY,
            flags: 0,
            cid: 1,
            nsid: 0,
            _reserved: 0,
            mptr: 0,
            prp1: self.id_buf_phys,
            prp2: 0,
            _reserved2: [0; 6],
        };

        // DW10: CNS=0x01 (Identify Controller), CNTID=0 (bits 31:16).
        // Раньше здесь стояло 0x0001_0000: это CNTID=1 при CNS=0, то есть
        // Identify Namespace с несуществующим CNTID — QEMU отвечал SC=0x0B.
        let dw10: u32 = 0x01;
        cmd._reserved2[0] = dw10;

        match self.admin_submit(&cmd) {
            Some(comp) => {
                let sc = (comp.status >> 1) & 0x7F;
                if sc == 0 {
                    // Парсим данные Identify Controller
                    let data = core::slice::from_raw_parts(self.id_buf as *const u16, 2048);

                    // Поля Identify Controller: serial — bytes 4..24 (words 2..11),
                // model — bytes 24..64 (words 12..31). Раньше индексы были
                // сдвинуты на слово и выводили мусор.
                let serial_words = 10;
                let mut serial_raw = [0u8; 20];
                for i in 0..serial_words {
                    let w = data[2 + i];
                    serial_raw[i * 2] = w as u8;
                    serial_raw[i * 2 + 1] = (w >> 8) as u8;
                }
                let serial_end = serial_raw.iter().rposition(|&b| b != b' ' && b != 0).map_or(0, |i| i + 1);
                let serial = alloc::string::String::from_utf8_lossy(&serial_raw[..serial_end]);

                let mut model_raw = [0u8; 40];
                for i in 0..20 {
                    let w = data[12 + i];
                    model_raw[i * 2] = w as u8;
                    model_raw[i * 2 + 1] = (w >> 8) as u8;
                }
                let model_end = model_raw.iter().rposition(|&b| b != b' ' && b != 0).map_or(0, |i| i + 1);
                let model = alloc::string::String::from_utf8_lossy(&model_raw[..model_end]);

                self.model = alloc::string::String::from(model.as_ref());
                self.serial = alloc::string::String::from(serial.as_ref());
                println!("[NVMe] Controller: {}", model);
                println!("[NVMe] Serial number: {}", serial);
                println!("[NVMe] Maximum queue entries: {}", data[256] as u32 + 1);
                } else {
                    println!("[NVMe] Identify failed: SC={:#x}", sc);
                }
            }
            None => {
                println!("[NVMe] Identify command failed");
            }
        }
    }

    /// Инициализировать I/O queues
    unsafe fn create_io_queues(&mut self) -> bool {
        // Выделяем память для I/O queues (по 64 записи каждая)
        let sq_layout = core::alloc::Layout::from_size_align(
            core::mem::size_of::<NvmeSubQueueEntry>() * 64, 4096
        ).unwrap();
        let cq_layout = core::alloc::Layout::from_size_align(
            core::mem::size_of::<NvmeCompQueueEntry>() * 64, 4096
        ).unwrap();

        self.io_sq = alloc::alloc::alloc_zeroed(sq_layout) as *mut NvmeSubQueueEntry;
        self.io_cq = alloc::alloc::alloc_zeroed(cq_layout) as *mut NvmeCompQueueEntry;

        if self.io_sq.is_null() || self.io_cq.is_null() {
            println!("[NVMe] Failed to allocate I/O queues");
            return false;
        }

        let (Some(io_sq_phys), Some(io_cq_phys)) = (
            dma_phys(self.io_sq as u64),
            dma_phys(self.io_cq as u64),
        ) else {
            println!("[NVMe] I/O queues are not DMA-addressable");
            return false;
        };
        self.io_sq_phys = io_sq_phys;
        self.io_cq_phys = io_cq_phys;

        // Создаём I/O Completion Queue (opcode 0x05)
        let mut cq_cmd = NvmeSubQueueEntry {
            opcode: NVME_ADMIN_CREATE_IO_CQ,
            flags: 0,
            cid: 2,
            nsid: 0,
            _reserved: 0,
            mptr: 0,
            prp1: self.io_cq_phys,
            prp2: 0,
            _reserved2: [0; 6],
        };
        // DW10: QID=0, QSIZE=63 (64 entries - 1)
        cq_cmd._reserved2[0] = (63 << 16) | 1; // QSIZE=63, QID=1
        // DW11: IV=0, IEN=0, PC=1 (physically contiguous). Раньше здесь
        // стояло 0x3: PC=0, то есть QEMU ждал PRP-list, а получал страницу.
        cq_cmd._reserved2[1] = 0x00000001; // PC=1 (bit 0), IEN=0

        match self.admin_submit(&cq_cmd) {
            Some(comp) => {
                let sc = (comp.status >> 1) & 0x7F;
                if sc != 0 {
                    let status_raw = comp.status;
                    let opcode_raw = cq_cmd.opcode;
                    let prp1_raw = cq_cmd.prp1;
                    println!("[NVMe] Failed to create I/O CQ: SC={:#x} status={:#x} opcode={:#x} prp1={:#x}",
                        sc, status_raw, opcode_raw, prp1_raw);
                    return false;
                }
            }
            None => return false,
        }

        // Создаём I/O Submission Queue (opcode 0x01)
        let mut sq_cmd = NvmeSubQueueEntry {
            opcode: NVME_ADMIN_CREATE_IO_SQ,
            flags: 0,
            cid: 3,
            nsid: 0,
            _reserved: 0,
            mptr: 0,
            prp1: self.io_sq_phys,
            prp2: 0,
            _reserved2: [0; 6],
        };
        // DW10: QSIZE=63, QID=0
        sq_cmd._reserved2[0] = (63 << 16) | 1; // QSIZE=63, QID=1
        // DW11: CQID=0 (associated CQ), PC=1, QPRIO=0
        sq_cmd._reserved2[1] = 0x00010001; // CQID=1, PC=1

        match self.admin_submit(&sq_cmd) {
            Some(comp) => {
                let sc = (comp.status >> 1) & 0x7F;
                if sc != 0 {
                    println!("[NVMe] Failed to create I/O SQ: SC={:#x}", sc);
                    return false;
                }
            }
            None => return false,
        }

        println!("[NVMe] I/O queues created (SQ + CQ)");
        true
    }

    /// Идентифицировать namespace
    unsafe fn identify_namespace(&mut self) -> bool {
        let buf_layout = core::alloc::Layout::from_size_align(4096, 4096).unwrap();
        let buf = alloc::alloc::alloc_zeroed(buf_layout);
        if buf.is_null() { return false; }
        let Some(buf_phys) = dma_phys(buf as u64) else {
            alloc::alloc::dealloc(buf, buf_layout);
            return false;
        };

        let mut cmd = NvmeSubQueueEntry {
            opcode: NVME_ADMIN_IDENTIFY,
            flags: 0,
            cid: 4,
            nsid: 1, // Namespace 1
            _reserved: 0,
            mptr: 0,
            prp1: buf_phys,
            prp2: 0,
            _reserved2: [0; 6],
        };
        // DW10: CSTYPE=0 (Namespace Identify), CNS=0
        cmd._reserved2[0] = 0x00000000;

        let geometry = match self.admin_submit(&cmd) {
            Some(comp) => {
                let sc = (comp.status >> 1) & 0x7FF;
                if sc == 0 {
                    namespace_geometry(&*buf.cast::<[u8; PRP_PAGE]>())
                } else {
                    println!("[NVMe] Namespace Identify failed: SC={:#x}", sc);
                    None
                }
            }
            None => None,
        };

        // On timeout, the controller may still access this buffer. Leave it
        // reserved for the rest of the boot and never submit on these queues again.
        if !self.retired { alloc::alloc::dealloc(buf, buf_layout); }
        let Some((blocks, block_size)) = geometry else {
            println!("[NVMe] Namespace 1 unavailable or unsupported format (need 512 or 4096 bytes, no metadata)");
            return false;
        };
        (self.total_blocks, self.block_size) = (blocks, block_size);
        println!("[NVMe] Namespace 1: {} blocks, {} bytes/block", blocks, block_size);
        true
    }
}

/// The HHDM is not guaranteed to cover MMIO placed high by firmware.
fn mmio_mapped(bar: u64, base: u64, last: u64) -> bool {
    (0..=last).step_by(PRP_PAGE).chain(core::iter::once(last)).all(|offset| {
        bar.checked_add(offset).is_some_and(|phys| {
            base.checked_add(offset).and_then(paging::virt_to_phys) == Some(phys)
        })
    })
}

/// Глобальный NVMe контроллер
static NVME: Once<NvmeDevice> = Once::new();

struct NvmeDevice {
    controller: IoSlot<NvmeController>,
    blocks: u64,
    block_size: u32,
    model: alloc::string::String,
    serial: alloc::string::String,
}

fn with_controller<R>(op: impl FnOnce(&mut NvmeController) -> Result<R, FsError>) -> Result<R, FsError> {
    NVME.get().ok_or(FsError::IoError)?.controller.with(op)
}

/// Инициализация NVMe драйвера
pub fn init() {
    // Initialization is BSP-only. Never reset a published controller.
    if is_available() { return; }
    println!("[NVMe] Searching for NVMe controller...");

    // Ищем NVMe через PCI (class 0x01, subclass 0x08)
    let nvme_device = match super::pci::find_device(0x01, 0x08) {
        Some(d) => d,
        None => {
            println!("[NVMe] NVMe controller not found");
            return;
        }
    };

    println!("[NVMe] Found PCI controller [{:02X}:{:02X}.{}]",
        nvme_device.bus, nvme_device.dev, nvme_device.func);
    println!("[NVMe]   Vendor: {:04X} Device: {:04X}",
        nvme_device.vendor_id, nvme_device.device_id);

    // PCI has already combined the two halves and applied any BAR relocation.
    let bar0 = nvme_device.bar0_phys();
    if bar0 == 0 {
        println!("[NVMe] ERROR: no usable memory BAR0");
        return;
    }
    let Some(mmio_base) = paging::hhdm_offset().checked_add(bar0) else { return; };
    if !mmio_mapped(bar0, mmio_base, NVME_REG_ACQ + 7) {
        println!("[NVMe] BAR0 {:#x} is not mapped", bar0);
        return;
    }
    unsafe { super::pci::enable_bus_master(nvme_device.bus, nvme_device.dev, nvme_device.func); }
    NVME_BASE.store(mmio_base, Ordering::SeqCst);

    println!("[NVMe] BAR0: phys={:#x} virt={:#x}", bar0, mmio_base);

    unsafe {
        // Читаем CAP для определения doorbell stride
        let cap = nvme_read64(NVME_REG_CAP);
        let doorbell_stride = 4u64 << ((cap >> 32) & 0xF); // CAP.DSTRD
        println!("[NVMe] CAP: doorbell stride = {}", doorbell_stride);

        if cap & (0xf << 48) != 0 || cap & (1 << 37) == 0 || cap & 0xffff < 63 {
            println!("[NVMe] Unsupported CAP: need NVM commands, 4 KiB pages and 64 queue entries");
            return;
        }
        if !mmio_mapped(bar0, mmio_base, 0x1000 + 3 * doorbell_stride + 3) {
            println!("[NVMe] Doorbell registers are not mapped");
            return;
        }

        // Сброс контроллера — обнуляем CC
        nvme_write32(NVME_REG_CC, 0);

        // Ждём пока CSTS.RDY станет 0 — тоже по времени, а не по итерациям.
        let deadline = wait_deadline_ms(2000);
        while nvme_read32(NVME_REG_CSTS) & CSTS_RDY != 0 {
            if wait_expired(deadline) {
                println!("[NVMe] Warning: controller reset timed out (CSTS.RDY=1)");
                return;
            }
        }

        println!("[NVMe] Controller reset; starting initialization");

        // Выделяем Admin queues (64 записи каждая)
        let sq_layout = core::alloc::Layout::from_size_align(
            core::mem::size_of::<NvmeSubQueueEntry>() * 64, 4096
        ).unwrap();
        let cq_layout = core::alloc::Layout::from_size_align(
            core::mem::size_of::<NvmeCompQueueEntry>() * 64, 4096
        ).unwrap();

        let admin_sq = alloc::alloc::alloc_zeroed(sq_layout) as *mut NvmeSubQueueEntry;
        let admin_cq = alloc::alloc::alloc_zeroed(cq_layout) as *mut NvmeCompQueueEntry;

        if admin_sq.is_null() || admin_cq.is_null() {
            println!("[NVMe] ERROR: failed to allocate Admin queues");
            return;
        }

        let (Some(admin_sq_phys), Some(admin_cq_phys)) = (
            dma_phys(admin_sq as u64),
            dma_phys(admin_cq as u64),
        ) else {
            println!("[NVMe] ERROR: admin queues are not DMA-addressable");
            return;
        };

        println!("[NVMe] Admin SQ: virt={:#x} phys={:#x}", admin_sq as u64, admin_sq_phys);
        println!("[NVMe] Admin CQ: virt={:#x} phys={:#x}", admin_cq as u64, admin_cq_phys);

        // Устанавливаем AQA (Admin Queue Attributes)
        // AQA: ACQS (bits 27:16) = 63, ASQS (bits 11:0) = 63
        nvme_write32(NVME_REG_AQA, (63 << 16) | 63);

        // Устанавливаем ASQ (Admin Submission Queue Base Address)
        nvme_write64(NVME_REG_ASQ, admin_sq_phys);

        // Устанавливам ACQ (Admin Completion Queue Base Address)
        nvme_write64(NVME_REG_ACQ, admin_cq_phys);

        // Включаем контроллер — CC.EN=1
        let cc = CC_EN
            | CC_CSS_NVM
            | CC_MPS_4K
            | CC_AMS_RR
            | CC_SHN_NONE
            | CC_IOSQES
            | CC_IOCQES;
        nvme_write32(NVME_REG_CC, cc);

        println!("[NVMe] CC written: {:#x}; waiting for CSTS.RDY...", cc);

        // Ждём пока CSTS.RDY станет 1 (по времени, см. `wait_deadline_ms`).
        let deadline = wait_deadline_ms(5000);
        while nvme_read32(NVME_REG_CSTS) & CSTS_RDY == 0 {
            if wait_expired(deadline) {
                println!("[NVMe] ERROR: timed out waiting for CSTS.RDY");
                println!("[NVMe]   CSTS = {:#x}", nvme_read32(NVME_REG_CSTS));
                return;
            }
        }

        println!("[NVMe] Controller ready (CSTS.RDY=1)");

        let mut controller = NvmeController {
            retired: false,
            mmio_base,
            doorbell_stride,
            admin_sq,
            admin_cq,
            admin_sq_phys,
            admin_cq_phys,
            admin_sq_tail: 0,
            admin_cq_head: 0,
            admin_phase: true,
            io_sq: core::ptr::null_mut(),
            io_cq: core::ptr::null_mut(),
            io_sq_phys: 0,
            io_cq_phys: 0,
            io_sq_tail: 0,
            io_cq_head: 0,
            io_phase: true,
            block_size: 0,
            total_blocks: 0,
            ns_id: 1,
            id_buf: core::ptr::null_mut(),
            id_buf_phys: 0,
            model: alloc::string::String::new(),
            serial: alloc::string::String::new(),
        };

        // Identify Controller
        controller.identify_controller();
        // Identify uses one fixed-size Admin buffer. Reject unsupported formats
        // before creating I/O queues, registering the disk or issuing data I/O.
        if controller.retired || !controller.identify_namespace() { return; }

        // Создаём I/O очереди
        if !controller.create_io_queues() {
            println!("[NVMe] ERROR: failed to create I/O queues");
            return;
        }

        println!("[NVMe] Driver initialized successfully");

        NVME.call_once(|| NvmeDevice {
            blocks: controller.total_blocks,
            block_size: controller.block_size,
            model: core::mem::take(&mut controller.model),
            serial: core::mem::take(&mut controller.serial),
            controller: IoSlot::new(controller),
        });
    }
}

impl NvmeController {
    /// Одна NVMe-команда I/O с одним PRP1.
    ///
    /// PRP1 описывает только одну страницу. Передачи больше страницы без
    /// PRP2/PRP-list контроллер трактует неопределённо: часть данных может
    /// уйти в физическую память за буфером и повредить кучу. Поэтому все
    /// чтения/записи режутся на куски не больше 4096 байт (см. `read_dev` /
    /// `write_dev`).
    unsafe fn submit_io(
        &mut self,
        opcode: u8,
        cid: u16,
        lba: u64,
        blocks: u32,
        dma_phys: u64,
    ) -> Result<(), crate::fs::vfs::FsError> {
        if opcode != NVME_IO_FLUSH && (!prp_transfer_fits(self.block_size, blocks, dma_phys)
            || lba.checked_add(u64::from(blocks)).is_none_or(|end| end > self.total_blocks))
        {
            return Err(FsError::IoError);
        }
        let mut cmd = NvmeSubQueueEntry {
            opcode,
            flags: 0,
            cid,
            nsid: self.ns_id,
            _reserved: 0,
            mptr: 0,
            prp1: dma_phys,
            prp2: 0,
            _reserved2: [0; 6],
        };

        cmd._reserved2[0] = lba as u32;
        cmd._reserved2[1] = (lba >> 32) as u32;
        if opcode != NVME_IO_FLUSH { cmd._reserved2[2] = blocks - 1; }

        match self.io_submit(&cmd) {
            Some(comp) => {
                let sc = (comp.status >> 1) & 0x7FF;
                if sc == 0 {
                    Ok(())
                } else {
                    Err(crate::fs::vfs::FsError::IoError)
                }
            }
            None => Err(crate::fs::vfs::FsError::IoError),
        }
    }

    /// Читает `blocks` логических блоков устройства начиная с `lba`.
    ///
    /// `crate::fs` работает в 512-байтных секторах. На NVMe с 4Kn
    /// (`block_size == 4096`) один такой сектор — это 1/8 блока, поэтому
    /// публичный `DiskIo::read` ниже делает bounce-buffer.
    unsafe fn read_dev(&mut self, lba: u64, blocks: u32, buf: &mut [u8]) -> Result<(), crate::fs::vfs::FsError> {
        if self.retired { return Err(crate::fs::vfs::FsError::IoError); }
        if blocks == 0 {
            return Ok(());
        }

        let bs = self.block_size as usize;
        let buf_size = self.check_blocks(lba, blocks, buf.len())?;
        let mut dma = DmaBuffer::allocate(PRP_PAGE).ok_or(FsError::IoError)?;
        let mut done = 0usize;
        let mut current_lba = lba;

        while done < buf_size {
            let chunk = (buf_size - done).min(PRP_PAGE);
            let chunk_blocks = (chunk / bs) as u32;
            let result = self.submit_io(NVME_IO_READ, 10, current_lba, chunk_blocks, dma.physical_address() as u64);
            if self.retired {
                // Timeout may leave the command in flight.
                core::mem::forget(dma);
                return result;
            }
            result?;
            buf[done..done + chunk].copy_from_slice(&dma.as_mut_slice()[..chunk]);

            done += chunk;
            current_lba += chunk_blocks as u64;
        }
        Ok(())
    }

    /// Записывает `blocks` логических блоков устройства начиная с `lba`.
    unsafe fn write_dev(&mut self, lba: u64, blocks: u32, buf: &[u8]) -> Result<(), crate::fs::vfs::FsError> {
        if self.retired { return Err(crate::fs::vfs::FsError::IoError); }
        if blocks == 0 {
            return Ok(());
        }

        let bs = self.block_size as usize;
        let buf_size = self.check_blocks(lba, blocks, buf.len())?;
        let mut dma = DmaBuffer::allocate(PRP_PAGE).ok_or(FsError::IoError)?;
        let mut done = 0usize;
        let mut current_lba = lba;

        while done < buf_size {
            let chunk = (buf_size - done).min(PRP_PAGE);
            let chunk_blocks = (chunk / bs) as u32;

            dma.as_mut_slice()[..chunk].copy_from_slice(&buf[done..done + chunk]);
            let result = self.submit_io(NVME_IO_WRITE, 11, current_lba, chunk_blocks, dma.physical_address() as u64);
            if self.retired {
                core::mem::forget(dma);
                return result;
            }
            result?;

            done += chunk;
            current_lba += chunk_blocks as u64;
        }
        Ok(())
    }

    fn check_blocks(&self, lba: u64, blocks: u32, len: usize) -> Result<usize, FsError> {
        if !prp_transfer_fits(self.block_size, 1, 0)
            || lba.checked_add(u64::from(blocks)).is_none_or(|end| end > self.total_blocks)
        {
            return Err(FsError::IoError);
        }
        (blocks as usize).checked_mul(self.block_size as usize).filter(|&bytes| bytes <= len)
            .ok_or(FsError::IoError)
    }

    fn check_bytes(&self, offset: u64, len: usize) -> Result<usize, FsError> {
        if self.retired || !prp_transfer_fits(self.block_size, 1, 0) {
            return Err(FsError::IoError);
        }
        let capacity = self.total_blocks.checked_mul(u64::from(self.block_size)).ok_or(FsError::IoError)?;
        if offset.checked_add(len as u64).is_none_or(|end| end > capacity) {
            return Err(FsError::IoError);
        }
        Ok(self.block_size as usize)
    }

    /// Чтение с произвольным байтовым смещением (адаптер 512 → block_size).
    fn read_bytes(&mut self, mut offset: u64, mut buf: &mut [u8]) -> Result<(), FsError> {
        let bs = self.check_bytes(offset, buf.len())?;
        let mut tmp = [0u8; PRP_PAGE];
        while !buf.is_empty() {
            let lba = offset / bs as u64;
            let within = (offset % bs as u64) as usize;
            let n = if within == 0 && buf.len() >= bs {
                let blocks = u32::try_from(buf.len() / bs).map_err(|_| FsError::IoError)?;
                unsafe { self.read_dev(lba, blocks, buf)?; }
                blocks as usize * bs
            } else {
                unsafe { self.read_dev(lba, 1, &mut tmp)?; }
                let n = (bs - within).min(buf.len());
                buf[..n].copy_from_slice(&tmp[within..within + n]);
                n
            };
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    /// Запись с произвольным байтовым смещением: при неполном блоке делает
    /// read-modify-write, чтобы не затереть соседние 512-байтные сектора.
    fn write_bytes(&mut self, mut offset: u64, mut buf: &[u8]) -> Result<(), FsError> {
        let bs = self.check_bytes(offset, buf.len())?;
        let mut tmp = [0u8; PRP_PAGE];
        while !buf.is_empty() {
            let lba = offset / bs as u64;
            let within = (offset % bs as u64) as usize;
            let n = if within == 0 && buf.len() >= bs {
                let blocks = u32::try_from(buf.len() / bs).map_err(|_| FsError::IoError)?;
                unsafe { self.write_dev(lba, blocks, buf)?; }
                blocks as usize * bs
            } else {
                unsafe { self.read_dev(lba, 1, &mut tmp)?; }
                let n = (bs - within).min(buf.len());
                tmp[within..within + n].copy_from_slice(&buf[..n]);
                unsafe { self.write_dev(lba, 1, &tmp)?; }
                n
            };
            offset += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }
}

/// Обёртка над глобальным NVMe-контроллером для VFS/block layer.
///
/// IoSlot отдаёт контроллер на весь запрос (включая read-modify-write),
/// не удерживая спинлок. Повторный вход получает Busy, геометрия неизменна.
pub struct NvmeDisk;

impl crate::fs::disk::DiskIo for NvmeDisk {
    fn flush(&mut self) -> Result<(), crate::fs::vfs::FsError> {
        with_controller(DiskIo::flush)
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), crate::fs::vfs::FsError> {
        with_controller(|ctrl| ctrl.read(sector, buf))
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), crate::fs::vfs::FsError> {
        with_controller(|ctrl| ctrl.write(sector, buf))
    }

    fn sector_size(&self) -> usize {
        NVME.get().map_or(512, |device| device.block_size as usize)
    }

    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), crate::fs::vfs::FsError> {
        with_controller(|ctrl| ctrl.read_lba(lba, buf))
    }
}

/// Реализация DiskIo для NVMe (оставлена для прямого доступа к контроллеру).
impl crate::fs::disk::DiskIo for NvmeController {
    fn flush(&mut self) -> Result<(), crate::fs::vfs::FsError> {
        unsafe { self.submit_io(NVME_IO_FLUSH, 12, 0, 0, 0) }
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), crate::fs::vfs::FsError> {
        self.read_bytes(sector.checked_mul(512).ok_or(FsError::IoError)?, buf)
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), crate::fs::vfs::FsError> {
        self.write_bytes(sector.checked_mul(512).ok_or(FsError::IoError)?, buf)
    }

    fn sector_size(&self) -> usize {
        self.block_size as usize
    }

    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), crate::fs::vfs::FsError> {
        let ss = self.block_size as usize;
        let mut tmp = [0u8; PRP_PAGE];
        unsafe { self.read_dev(lba, 1, &mut tmp)? };
        let count = buf.len().min(ss);
        buf[..count].copy_from_slice(&tmp[..count]);
        Ok(())
    }
}

/// Создать NVMe DiskIo объект для подключения к файловой системе.
pub fn create_disk() -> Option<crate::alloc::boxed::Box<dyn crate::fs::disk::DiskIo>> {
    if is_available() {
        Some(crate::alloc::boxed::Box::new(NvmeDisk))
    } else {
        None
    }
}

/// Проверить, доступен ли NVMe контроллер
pub fn is_available() -> bool {
    NVME.get().is_some()
}

/// Модель и серийный номер контроллера (для `disks`).
pub fn metadata() -> Option<(alloc::string::String, alloc::string::String)> {
    NVME.get().map(|d| (d.model.clone(), d.serial.clone()))
}

/// Получить информацию о диске
pub fn disk_info() -> Option<(u64, u32)> {
    NVME.get().map(|d| (d.blocks, d.block_size))
}

#[cfg(test)]
#[test]
fn reentrant_io_returns_busy_without_hiding_the_namespace() {
    let controller = NvmeController { block_size: 4096, total_blocks: 32, ..Default::default() };
    NVME.call_once(|| NvmeDevice {
        blocks: 32, block_size: 4096,
        model: "test model".into(), serial: "test serial".into(),
        controller: IoSlot::new(controller),
    });
    let result: Result<(), FsError> = with_controller(|_| {
        let mut disk = create_disk().unwrap();
        assert_eq!(disk_info(), Some((32, 4096)));
        assert_eq!(metadata(), Some(("test model".into(), "test serial".into())));
        assert_eq!(disk.sector_size(), 4096);
        assert_eq!(disk.read(0, &mut [0; 512]), Err(FsError::Busy));
        assert_eq!(disk.read_lba(0, &mut [0; 4096]), Err(FsError::Busy));
        assert_eq!(disk.write(0, &[0; 512]), Err(FsError::Busy));
        assert_eq!(disk.flush(), Err(FsError::Busy));
        Err(FsError::IoError)
    });
    assert_eq!(result, Err(FsError::IoError));
    // No MMIO needed to validate empty requests; ownership was returned
    // even though the outer operation failed.
    let mut disk = create_disk().unwrap();
    assert_eq!(disk.read(0, &mut []), Ok(()));
    assert_eq!(disk.write(0, &[]), Ok(()));
}
