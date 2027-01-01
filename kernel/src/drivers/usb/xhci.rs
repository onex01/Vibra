// xHCI — рабочий lifecycle для BSP: BIOS handoff, reset, DCBAA, command ring,
// event ring (ERST), перечисление портов, USB HID boot keyboard и USB
// mass storage (bulk endpoints).
//
// Драйвер намеренно polling-based: во время boot прерывания ещё выключены,
// а на реальном железе MSI/MSI-X для xHCI требует отдельной инфраструктуры.
// `poll_events()` вызывается из `keyboard::poll_key()` и добирает события;
// `bulk_transfer()` / `control()` — синхронные, с ожиданием Transfer Event,
// при этом «чужие» события (отчёты клавиатуры) не теряются.
//
// Все ожидания ограничены по времени, с запасным лимитом при остановке часов.

use crate::memory::dma::DmaBuffer;
use crate::println;
use alloc::string::String;
use alloc::vec::Vec;
use super::controllers::Controllers;
use super::storage::BulkWait;

const TRB_SIZE: usize = 16;
const RING_TRBS: usize = 256;

// TRB types (xHCI 1.1, table 6-91)
const TRB_NORMAL: u32 = 1;
const TRB_SETUP_STAGE: u32 = 2;
const TRB_DATA_STAGE: u32 = 3;
const TRB_STATUS_STAGE: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_ENDPOINT: u32 = 14;
const TRB_STOP_ENDPOINT: u32 = 15;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_COMMAND_COMPLETION: u32 = 33;
const TRB_PORT_STATUS_CHANGE: u32 = 34;

fn command_control(trb_type: u32, slot: u8, dci: u8) -> u32 {
    (trb_type << 10) | ((dci as u32 & 0x1f) << 16) | ((slot as u32) << 24)
}

// Completion codes
const CC_SUCCESS: u32 = 1;
const CC_STALL: u32 = 6;
const CC_SHORT_PACKET: u32 = 13;

// Endpoint types (xHCI 6.2.3, table 6-7)
const EP_TYPE_BULK_OUT: u32 = 2;
const EP_TYPE_INTERRUPT_IN: u32 = 7;
const EP_TYPE_BULK_IN: u32 = 6;

// Operational registers
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;

const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_CNR: u32 = 1 << 11;

// Interrupter 0 (runtime)
const IR0_ERSTSZ: u64 = 0x28;
const IR0_ERSTBA: u64 = 0x30;
const IR0_ERDP: u64 = 0x38;

// PORTSC
const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_SPEED_SHIFT: u32 = 10;
const PORTSC_CSC: u32 = 1 << 17;
const PORTSC_WRC: u32 = 1 << 19;
const PORTSC_PRC: u32 = 1 << 21;
const PORTSC_WPR: u32 = 1 << 31;
/// Write-1-to-clear bits (CSC..CEC).
const PORTSC_RW1C: u32 = 0x7F << 17;

const SPEED_FULL: u32 = 1;
const SPEED_LOW: u32 = 2;
const SPEED_HIGH: u32 = 3;
const SPEED_SUPER: u32 = 4;

/// Начальный размер пакета EP0 по скорости.
///
/// USB 2.0: full/low — 8 байт, high — 64. USB 3.x (SuperSpeed): **всегда**
/// 512, и `bMaxPacketSize0` в дескрипторе обязан быть 9 (2^9 = 512).
/// Раньше здесь стояло 64, и на любом USB3-порту Address Device уходил с
/// заниженным пакетом — устройства не перечислялись вообще.
fn ep0_max_packet(speed: u32) -> u16 {
    match speed {
        SPEED_SUPER => 512,
        SPEED_HIGH => 64,
        _ => 8,
    }
}

/// Таймауты USB-операций, в миллисекундах.
///
/// Это не «сколько ждать в среднем», а верхняя граница, после которой
/// устройство считается неотвечающим. Раньше здесь были бюджеты итераций
/// (2M/4M/20M), и они зависели от `opt-level` и стоимости MMIO.
const COMMAND_TIMEOUT_MS: u64 = 200;
// Unlike most commands, Address Device with BSR=0 includes a bus transaction
// (SET_ADDRESS). Give only this command extra time; other command waits still
// have the shorter bound, and any unconfirmed timeout still quarantines DMA.
const ADDRESS_DEVICE_TIMEOUT_MS: u64 = 1_000;
const CONTROL_TIMEOUT_MS: u64 = 300;
const BULK_TIMEOUT_MS: u64 = 500;
const PORT_RESET_TIMEOUT_MS: u64 = 500;
const PORT_RESET_RECOVERY_MS: u64 = 10;
// Linux also allows 10 ms for SET_ADDRESS to settle before issuing EP0 I/O.
const SET_ADDRESS_RECOVERY_MS: u64 = 10;
const CONTROLLER_TIMEOUT_MS: u64 = 1_000;
const LEGACY_HANDOFF_TIMEOUT_MS: u64 = 1_000;

/// Максимум данных в одном bulk TRB (17-битное поле длины TRB).
const MAX_BULK_CHUNK: usize = 32 * 1024;

/// Расшифровка PORTSC для диагностики.
///
/// Голый `0x2a0` ничего не говорит: это `PP=1`, `PLS=5 (RxDetect)`, `CCS=0`,
/// то есть порт запитан, но подключения не видит. Без текста приходится
/// держать таблицу битов в голове.
pub fn describe_portsc(portsc: u32) -> String {
    use alloc::format;
    let pls = (portsc >> 5) & 0xF;
    let pls_name = match pls {
        0 => "U0",
        1 => "U1",
        2 => "U2",
        3 => "U3/Suspend",
        4 => "Disabled",
        5 => "RxDetect",
        6 => "Inactive",
        7 => "Polling",
        8 => "Recovery",
        9 => "HotReset",
        10 => "Compliance",
        11 => "Test",
        15 => "Resume",
        _ => "reserved",
    };
    let mut text = format!("PLS={}({})", pls, pls_name);
    if portsc & PORTSC_CCS != 0 {
        text.push_str(" CCS");
    }
    if portsc & PORTSC_PED != 0 {
        text.push_str(" PED");
    }
    if portsc & PORTSC_PP != 0 {
        text.push_str(" PP");
    } else {
        text.push_str(" UNPOWERED");
    }
    text
}

pub fn speed_name(speed: u32) -> &'static str {
    match speed {
        SPEED_FULL => "full",
        SPEED_LOW => "low",
        SPEED_HIGH => "high",
        SPEED_SUPER => "super",
        _ => "unknown",
    }
}

/// Ошибки HCD-уровня. Классовые драйверы (storage) переводят их в `FsError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    Busy,
    /// Устройство/контроллер исчезли (или слот не найден).
    NoDevice,
    /// Transfer/command не завершился в пределах ограниченного ожидания.
    Timeout,
    /// Endpoint ответил STALL.
    Stall(u32),
    /// Некорректная длина или формат transfer.
    TransferFailed,
    Completion(u32),
    /// Не удалось выделить DMA-буфер.
    NoMemory,
    /// Запрос не поддержан драйвером.
    Unsupported,
}

/// Описание найденного USB-устройства (для `diag usb` и реестра устройств).
#[derive(Clone)]
pub struct UsbDeviceInfo {
    pub controller: usize,
    pub slot: u8,
    pub port: u8,
    pub speed: u32,
    pub vendor: u16,
    pub product: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// `keyboard`, `storage` или `unsupported`.
    pub kind: &'static str,
}

/// Параметры mass storage устройства, которое можно использовать как диск.
#[derive(Clone, Copy)]
pub struct StorageInfo {
    pub connection: u64,
    pub host: crate::drivers::usb::UsbHost,
    pub controller: usize,
    pub slot: u8,
    pub port: u8,
    pub vendor: u16,
    pub product: u16,
    pub max_transfer: usize,
    /// Скорость порта (`super` = USB3).
    pub speed: u32,
    /// `bMaxBurst` из SuperSpeed companion descriptor.
    pub max_burst: u8,
}

#[inline]
unsafe fn rd32(addr: u64) -> u32 {
    core::ptr::read_volatile(addr as *const u32)
}

#[inline]
unsafe fn wr32(addr: u64, value: u32) {
    core::ptr::write_volatile(addr as *mut u32, value);
}

#[inline]
unsafe fn wr64(addr: u64, value: u64) {
    wr32(addr, value as u32);
    wr32(addr + 4, (value >> 32) as u32);
}

/// Небольшая задержка без таймера (USB init идёт до timer::init).
fn delay(spins: u32) {
    for _ in 0..spins {
        core::hint::spin_loop();
    }
}

use crate::timer::deadline_ms;

/// Пока аппаратные часы недоступны, ограничиваем паузу числом итераций.
fn sleep_or_spin(ms: u64) {
    if crate::timer::source_hz() > 0 {
        crate::timer::sleep_ms(ms);
    } else {
        // Часы не готовы (ранний boot). Прокрутка не должна длиться
        // секундами: 20 мс на порт × 15 портов — это уже загрузка.
        delay(((ms as u32).saturating_mul(100_000)).min(200_000));
    }
}


/// Кольцо TRB (command / event / endpoint).
struct Ring {
    _dma: OwnedDma,
    phys: u64,
    virt: u64,
    /// Индекс следующего TRB для записи (producer) или чтения (consumer).
    index: usize,
    /// Producer/consumer Cycle State.
    cycle: bool,
}

impl Ring {
    fn new(ac64: bool) -> Option<Ring> {
        let dma = OwnedDma::allocate(ac64, RING_TRBS * TRB_SIZE)?;
        Some(Ring { phys: dma.phys(), virt: dma.virt(), _dma: dma, index: 0, cycle: true })
    }

    fn next_trb_phys(&self) -> u64 {
        self.phys + self.index as u64 * TRB_SIZE as u64
    }

    unsafe fn write_trb(&self, index: usize, param: u64, status: u32, control: u32) {
        let base = (self.virt as *mut u32).add(index * 4);
        core::ptr::write_volatile(base, param as u32);
        core::ptr::write_volatile(base.add(1), (param >> 32) as u32);
        core::ptr::write_volatile(base.add(2), status);
        core::ptr::write_volatile(base.add(3), control);
    }

    unsafe fn read_event(&self, index: usize) -> Option<Event> {
        let base = (self.virt as *const u32).add(index * 4);
        // The producer publishes the cycle bit after writing the payload.
        let control = core::ptr::read_volatile(base.add(3));
        if control & 1 != self.cycle as u32 {
            return None;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let lo = core::ptr::read_volatile(base) as u64;
        let hi = core::ptr::read_volatile(base.add(1)) as u64;
        let status = core::ptr::read_volatile(base.add(2));
        Some(Event { param: (hi << 32) | lo, status, control })
    }

    /// Инициализация Link TRB на последнем слоте (замыкает кольцо).
    unsafe fn init_link(&mut self) {
        self.write_trb(
            RING_TRBS - 1,
            self.phys,
            0,
            (TRB_LINK << 10) | (1 << 1) | self.cycle as u32, // TC=1
        );
    }

    /// Записывает TRB с текущим cycle bit и сдвигает producer.
    unsafe fn push(&mut self, param: u64, status: u32, control: u32) {
        self.write_trb(self.index, param, status, control | self.cycle as u32);
        self.index += 1;
        if self.index >= RING_TRBS - 1 {
            // Link TRB завершает сегмент и должен нести ТЕКУЩИЙ cycle state:
            // контроллер проверит его тем же CCS, с которым читал сегмент,
            // и только потом переключит свой Cycle State.
            let link = (self.virt as *mut u32).add((RING_TRBS - 1) * 4 + 3);
            let link_control = core::ptr::read_volatile(link);
            core::ptr::write_volatile(link, (link_control & !1) | self.cycle as u32);
            self.index = 0;
            self.cycle = !self.cycle;
        }
    }
}

struct OwnedDma(DmaBuffer);

// The allocation is uniquely owned and moves with the controller under XHCI.
// Hardware access is synchronized separately by command/transfer completion.
unsafe impl Send for OwnedDma {}

impl OwnedDma {
    fn allocate(ac64: bool, size: usize) -> Option<Self> {
        let dma = DmaBuffer::allocate(size)?;
        // Check the physical allocation, including page padding, before it
        // can be encoded in *any* controller-visible pointer.
        if !dma_range_supported(ac64, dma.physical_address() as u64, dma.allocated_len() as u64) {
            println!("[xHCI] DMA allocation outside controller address width");
            return None;
        }
        Some(Self(dma))
    }

    fn phys(&self) -> u64 { self.0.physical_address() as u64 }
    fn virt(&self) -> u64 { self.0.as_ptr() as u64 }
}

fn dma_range_supported(ac64: bool, start: u64, len: u64) -> bool {
    len.checked_sub(1)
        .and_then(|last| start.checked_add(last))
        .is_some_and(|last| ac64 || last <= u64::from(u32::MAX))
}

#[derive(Clone, Copy)]
struct Event {
    param: u64,
    status: u32,
    control: u32,
}

impl Event {
    fn trb_type(&self) -> u32 {
        (self.control >> 10) & 0x3F
    }
    fn completion_code(&self) -> u32 {
        (self.status >> 24) & 0xFF
    }
    fn slot(&self) -> u8 {
        ((self.control >> 24) & 0xFF) as u8
    }
    fn endpoint(&self) -> u8 {
        ((self.control >> 16) & 0x1F) as u8
    }
    /// Остаток непереданных байт (Transfer Event, status bits 0-23).
    fn transfer_length(&self) -> usize {
        (self.status & 0x00FF_FFFF) as usize
    }
}

struct HidKeyboard {
    slot: u8,
    /// Device Context Index (EP1 IN = 3).
    dci: u8,
    ring: Ring,
    report: OwnedDma,
    max_packet: u16,
    pending: bool,
    reports: u32,
}

/// Bulk endpoint массового запоминающего устройства.
struct BulkEndpoint {
    dci: u8,
    max_packet: u16,
    /// `None` только на время выполнения transfer (кольцо временно «взято»).
    ring: Option<Ring>,
}

/// USB mass storage (Bulk-Only Transport) устройство.
struct StorageDevice {
    connection: u64,
    slot: u8,
    port: u8,
    /// Скорость порта: по ней видно, идёт ли устройство как USB3.
    speed: u32,
    /// `bMaxBurst` из SuperSpeed companion (0 на USB 2.0).
    max_burst: u8,
    vendor: u16,
    product: u16,
    interface: u8,
    /// Адреса endpoint'ов нужны для ClearFeature(HALT).
    in_address: u8,
    out_address: u8,
    in_ep: BulkEndpoint,
    out_ep: BulkEndpoint,
    /// Максимальный размер одного bulk transfer (кратно max_packet).
    max_transfer: usize,
}

impl StorageDevice {
    fn endpoint(&mut self, dir_in: bool) -> &mut BulkEndpoint {
        if dir_in { &mut self.in_ep } else { &mut self.out_ep }
    }
}

/// Состояние слота: EP0 нужен классовым драйверам и после перечисления
/// (GET_MAX_LUN, Bulk-Only Reset), поэтому кольцо живёт в контроллере.
struct SlotState {
    slot: u8,
    port: u8,
    speed: u32,
    /// `None` только на время выполнения control transfer.
    ep0: Option<Ring>,
    context: Option<OwnedDma>,
    /// Transfer buffers still visible to the controller after a timeout.
    pending_dma: Option<OwnedDma>,
    failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandFailure {
    Timeout,
    DisableSlot(u32),
}

/// Keep the first cause when cleanup encounters an already quarantined ring.
#[derive(Clone, Copy)]
struct CommandFault {
    reason: CommandFailure,
    trb_type: u32,
    trb_phys: u64,
    slot: u8,
    dci: u8,
    submitted_ns: u64,
    observed_ms: u64,
    portsc: Option<(u8, u32)>,
    usbsts: u32,
    crcr_lo: u32,
    erdp: u64,
    late_completion: Option<(u32, u64)>, // completion code, observation time after submission (ms)
}

impl CommandFault {
    fn summary(&self) -> String {
        let port = self.portsc.map_or_else(String::new, |(port, portsc)| {
            alloc::format!(" port {} PORTSC={:#010x}", port, portsc)
        });
        let late = self.late_completion.map_or_else(|| String::from("none"), |(cc, ms)| {
            alloc::format!("cc={} observed at {} ms", cc, ms)
        });
        alloc::format!("{:?}; command {} slot {} dci {}{}, USBSTS={:#010x} CRCR.lo={:#010x} ERDP={:#018x}, TRB={:#018x}, fault observed at {} ms, late completion: {}",
            self.reason, self.trb_type, self.slot, self.dci, port,
            self.usbsts, self.crcr_lo, self.erdp, self.trb_phys, self.observed_ms, late)
    }
}

struct Controller {
    ac64: bool,
    op: u64,
    rt: u64,
    db: u64,
    max_ports: u8,
    dcbaa_virt: u64,
    _controller_dma: Vec<OwnedDma>,
    context_stride: u64,
    cmd: Ring,
    ev: Ring,
    keys: Vec<HidKeyboard>,
    storage: Vec<StorageDevice>,
    slots: Vec<SlotState>,
    devices: Vec<UsbDeviceInfo>,
    /// Сколько страниц scratchpad зарезервировано (нужно для Address Device).
    scratchpad_pages: usize,
    /// Разобранные расширенные возможности (xECP) — для `diag usb`.
    extended: ExtendedCaps,
    /// CSC survives acknowledgement by an event waiter, per root port.
    connection_changed: [bool; 256],
    /// Do not reuse the command ring or reclaim DMA on an unconfirmed cleanup.
    command_fault: Option<CommandFault>,
    command_dma: Vec<OwnedDma>,
    command_rings: Vec<Ring>,
    /// Перечисление портов уже выполнено.
    enumerated: bool,
    /// Неудачные перечисления по портам. Порт с ненулевым счётчиком не
    /// трогаем, пока не придёт новый CSC: перечисление блокирующее, а
    /// опрос идёт из цикла ввода каждые 500 мс.
    port_fail: [u8; 256],
}


impl Controller {
    fn port_reg(&self, port: u8) -> u64 {
        self.op + 0x400 + (port as u64 - 1) * 0x10
    }

    unsafe fn doorbell(&self, slot: u8, target: u32) {
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        wr32(self.db + (slot as u64) * 4, target);
    }

    unsafe fn context_command(&mut self, input: OwnedDma, trb_type: u32, slot: u8) -> Option<Event> {
        if self.command_fault.is_some() {
            return None;
        }
        let event = self.command(input.phys(), trb_type, slot);
        if event.is_none() {
            self.command_dma.push(input);
        }
        event
    }

    unsafe fn quarantine_command(
        &mut self, reason: CommandFailure, trb_type: u32, trb_phys: u64, slot: u8, dci: u8,
        submitted_ns: u64,
    ) {
        let fault = CommandFault {
            reason, trb_type, trb_phys, slot, dci,
            submitted_ns,
            observed_ms: crate::timer::now_ns().saturating_sub(submitted_ns) / 1_000_000,
            portsc: self.slots.iter().find(|state| state.slot == slot)
                .map(|state| (state.port, rd32(self.port_reg(state.port)))),
            usbsts: rd32(self.op + USBSTS),
            crcr_lo: rd32(self.op + CRCR),
            erdp: u64::from(rd32(self.rt + IR0_ERDP))
                | (u64::from(rd32(self.rt + IR0_ERDP + 4)) << 32),
            late_completion: None,
        };
        self.command_fault = Some(fault);
        println!("[xHCI] command ring quarantined; DMA retained until reboot: {}", fault.summary());
    }

    /// Запись PORTSC: PED (RW1CS) нельзя выставлять в 1 — это отключит порт.
    unsafe fn port_write(&self, port: u8, value: u32) {
        wr32(self.port_reg(port), value & !PORTSC_PED);
    }

    /// Consume the initial connect notification before beginning enumeration.
    /// A notification received during reset or enumeration still invalidates
    /// the new slot.
    unsafe fn port_clear_changes(&mut self, port: u8) {
        let value = rd32(self.port_reg(port));
        self.port_write(port, value & !(PORTSC_PR | PORTSC_WPR));
        self.connection_changed[port as usize] = false;
    }

    /// Читает следующее событие из event ring.
    unsafe fn next_event(&mut self) -> Option<Event> {
        let event = self.ev.read_event(self.ev.index)?;
        self.ev.index += 1;
        if self.ev.index >= RING_TRBS {
            self.ev.index = 0;
            self.ev.cycle = !self.ev.cycle;
        }
        // ERDP: advance the dequeue pointer; EHB is RW1C.
        let erdp = self.ev.phys + (self.ev.index as u64) * TRB_SIZE as u64;
        wr64(self.rt + IR0_ERDP, erdp);
        Some(event)
    }

    /// Отправляет команду в command ring и ждёт Command Completion Event.
    unsafe fn command(&mut self, param: u64, trb_type: u32, slot: u8) -> Option<Event> {
        self.command_full(param, trb_type, slot, 0)
    }

    unsafe fn command_full(
        &mut self,
        param: u64,
        trb_type: u32,
        slot: u8,
        dci: u8,
    ) -> Option<Event> {
        if self.command_fault.is_some() {
            return None;
        }
        let submitted = self.cmd.phys + self.cmd.index as u64 * TRB_SIZE as u64;
        self.cmd.push(param, 0, command_control(trb_type, slot, dci));
        let submitted_ns = crate::timer::now_ns();
        self.doorbell(0, 0);

        let timeout_ms = if trb_type == TRB_ADDRESS_DEVICE { ADDRESS_DEVICE_TIMEOUT_MS } else { COMMAND_TIMEOUT_MS };
        let mut deadline = deadline_ms(timeout_ms);
        loop {
            if deadline.expired() {
                self.quarantine_command(CommandFailure::Timeout, trb_type, submitted, slot, dci, submitted_ns);
                return None;
            }
            if let Some(event) = self.next_event() {
                if event.trb_type() == TRB_COMMAND_COMPLETION && event.param == submitted {
                    if trb_type == TRB_ADDRESS_DEVICE {
                        let observed_ms = crate::timer::now_ns().saturating_sub(submitted_ns) / 1_000_000;
                        if observed_ms >= COMMAND_TIMEOUT_MS {
                            println!("[xHCI] Address Device slot {}: completion cc={} observed at {} ms",
                                slot, event.completion_code(), observed_ms);
                        }
                    }
                    return Some(event);
                }
                self.dispatch_event(event);
            }
        }
    }

    unsafe fn drain_events(&mut self) {
        for _ in 0..64 {
            let Some(event) = self.next_event() else { break };
            self.dispatch_event(event);
        }
    }

    unsafe fn port_connection_valid(&self, port: u8) -> bool {
        !self.connection_changed[port as usize]
            && rd32(self.port_reg(port)) & (PORTSC_CCS | PORTSC_CSC) == PORTSC_CCS
    }

    /// Delay before the next bus transaction while still servicing HID and
    /// port changes. The caller must not continue on a replaced connection.
    unsafe fn settle_connection(&mut self, port: u8, ms: u64) -> bool {
        let mut deadline = deadline_ms(ms);
        while !deadline.expired() && self.port_connection_valid(port) {
            if let Some(event) = self.next_event() {
                self.dispatch_event(event);
            } else {
                core::hint::spin_loop();
            }
        }
        self.port_connection_valid(port)
    }

    unsafe fn disable_slot(&mut self, slot: u8) {
        // A previous timeout already quarantined this controller. Don't
        // report that a Disable Slot command failed when it was never sent.
        if self.command_fault.is_some() {
            return;
        }
        // Stop queuing HID transfers while the command waiter dispatches events.
        if let Some(key) = self.keys.iter_mut().find(|k| k.slot == slot) {
            key.pending = false;
        }
        self.devices.retain(|d| d.slot != slot);
        let trb = self.cmd.next_trb_phys();
        let submitted_ns = crate::timer::now_ns();
        let cc = self.command(0, TRB_DISABLE_SLOT, slot).map(|event| event.completion_code());
        if cc != Some(CC_SUCCESS) {
            // No proof of quiescence. Leave every allocation owned by the
            // controller and refuse further commands/IO until reboot.
            if let Some(cc) = cc {
                self.quarantine_command(CommandFailure::DisableSlot(cc), TRB_DISABLE_SLOT, trb, slot, 0, submitted_ns);
            }
            return;
        }
        wr64(self.dcbaa_virt + slot as u64 * 8, 0);
        self.keys.retain(|k| k.slot != slot);
        self.storage.retain(|d| d.slot != slot);
        self.slots.retain(|s| s.slot != slot);
    }

    /// Обрабатывает «чужие» события, пока ждём своё: иначе отчёты клавиатуры
    /// и изменения портов терялись бы на время длинного bulk transfer.
    unsafe fn dispatch_event(&mut self, event: Event) {
        match event.trb_type() {
            TRB_COMMAND_COMPLETION => {
                let Some(fault) = self.command_fault.as_mut() else { return };
                if fault.reason == CommandFailure::Timeout
                    && fault.trb_phys == event.param
                    && fault.late_completion.is_none()
                {
                    let observed_ms = crate::timer::now_ns().saturating_sub(fault.submitted_ns) / 1_000_000;
                    fault.late_completion = Some((event.completion_code(), observed_ms));
                    println!("[xHCI] late completion for command {} slot {} (cc={}, observed at {} ms); controller remains quarantined",
                        fault.trb_type, fault.slot, event.completion_code(), observed_ms);
                }
            }
            TRB_TRANSFER_EVENT => self.handle_keyboard_event(event),
            TRB_PORT_STATUS_CHANGE => {
                let port = ((event.param >> 24) & 0xFF) as u8;
                if port >= 1 && port <= self.max_ports {
                    let value = rd32(self.port_reg(port));
                    self.connection_changed[port as usize] |= value & PORTSC_CSC != 0;
                    self.port_write(port, value & !(PORTSC_PR | PORTSC_WPR));
                }
            }
            _ => {}
        }
    }

    /// Transfer Event клавиатуры: разбор отчёта + переотправка TRB.
    unsafe fn handle_keyboard_event(&mut self, event: Event) {
        let (slot, dci) = (event.slot(), event.endpoint());
        if self.command_fault.is_some() {
            return;
        }
        // A queued report can outlive its connection. Dispatch runs inside
        // command/transfer waits too, before hotplug has disabled the slot.
        let connected = self.slots.iter().any(|state|
            state.slot == slot && !state.failed && self.port_connection_valid(state.port)
        );
        let db = self.db;
        let Some(keyboard) = self
            .keys
            .iter_mut()
            .find(|k| k.slot == slot && k.dci == dci)
        else {
            return;
        };
        if !connected {
            keyboard.pending = false;
            return;
        }
        if !keyboard.pending {
            return;
        }

        let code = event.completion_code();
        if code == CC_SUCCESS || code == CC_SHORT_PACKET {
            // Boot-протокол всегда 8 байт; отчёт может быть короче только
            // при ошибке, поэтому читаем ровно 8.
            let report = core::slice::from_raw_parts(keyboard.report.virt() as *const u8, 8);
            crate::drivers::usb::hid::handle_boot_report(report);
            keyboard.reports = keyboard.reports.wrapping_add(1);
        } else if code == CC_STALL {
            // Boot-клавиатура не должна STALL'ить; отключаем опрос, чтобы
            // не крутить ошибку в цикле.
            keyboard.pending = false;
            return;
        }

        // Переотправляем TRB, иначе endpoint остановится после отчёта.
        keyboard.ring.push(
            keyboard.report.phys(),
            keyboard.max_packet as u32,
            (TRB_NORMAL << 10) | (1 << 5),
        );
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        wr32(db + (keyboard.slot as u64) * 4, keyboard.dci as u32);
    }

    /// Ждёт Transfer Event для указанного slot/DCI.
    /// Возвращает `(completion_code, residual)`.
    unsafe fn wait_transfer_event(
        &mut self,
        slot: u8,
        dci: u8,
        trb: u64,
        timeout_ms: u64,
    ) -> Option<(u32, usize)> {
        let mut deadline = deadline_ms(timeout_ms);
        loop {
            if deadline.expired() {
                return None;
            }
            let Some(event) = self.next_event() else {
                continue;
            };
            if event.trb_type() == TRB_TRANSFER_EVENT
                && event.slot() == slot
                && event.endpoint() == dci
                && event.control & (1 << 2) == 0 // ED=0: parameter is a TRB pointer
                && trb == event.param
            {
                return Some((event.completion_code(), event.transfer_length()));
            }
            self.dispatch_event(event);
        }
    }
}

unsafe fn control_transfer_raw(
    ctrl: &mut Controller,
    slot: u8,
    ring: &mut Ring,
    bm: u8,
    request: u8,
    value: u16,
    index: u16,
    data: Option<(usize, u64)>,
) -> Result<usize, UsbError> {
    let len = data.map_or(0, |(len, _)| len);
    let dir_in = bm & 0x80 != 0;

    let setup = (bm as u64)
        | ((request as u64) << 8)
        | ((value as u64) << 16)
        | ((index as u64) << 32)
        | ((len as u64) << 48);
    // IDT is required. TRT describes the direction of the data stage.
    let trt = if len == 0 { 0 } else if dir_in { 3 } else { 2 };
    let setup_trb = ring.next_trb_phys();
    ring.push(setup, 8, (TRB_SETUP_STAGE << 10) | (1 << 6) | (trt << 16));

    let data_trb = data.filter(|_| len > 0).map(|(_, phys)| {
        let ptr = ring.next_trb_phys();
        // ISP requests a Data Stage Transfer Event on a short IN. Status
        // has its own IOC; the data event does not complete the request.
        let control = (TRB_DATA_STAGE << 10) | if dir_in { (1 << 16) | (1 << 2) } else { 0 };
        ring.push(phys, len as u32, control);
        ptr
    });

    // Status stage идёт в противоположном направлении к data stage.
    let status_dir = if len == 0 || !dir_in { 1 << 16 } else { 0 };
    let status_trb = ring.next_trb_phys();
    ring.push(0, 0, (TRB_STATUS_STAGE << 10) | (1 << 5) | status_dir);

    ctrl.doorbell(slot, 1);
    let mut deadline = deadline_ms(CONTROL_TIMEOUT_MS);
    let mut received = len;
    loop {
        if deadline.expired() {
            return Err(UsbError::Timeout);
        }
        let Some(event) = ctrl.next_event() else { continue };
        if event.trb_type() != TRB_TRANSFER_EVENT || event.slot() != slot
            || event.endpoint() != 1 || event.control & (1 << 2) != 0
            || (event.param != setup_trb && Some(event.param) != data_trb && event.param != status_trb)
        {
            ctrl.dispatch_event(event);
            continue;
        }
        let code = event.completion_code();
        let residual = event.transfer_length();
        match code {
            CC_SUCCESS if event.param == status_trb && residual == 0 => return Ok(received),
            CC_SHORT_PACKET if dir_in && Some(event.param) == data_trb && residual <= len => {
                received = len - residual;
            }
            CC_STALL => return Err(UsbError::Stall(CC_STALL)),
            _ => return Err(UsbError::Completion(code)),
        }
    }
}

/// Control transfer с автоматическим DMA-буфером и владением EP0-кольцом.
unsafe fn slot_control(
    ctrl: &mut Controller,
    slot: u8,
    bm: u8,
    request: u8,
    value: u16,
    index: u16,
    mut data: Option<&mut [u8]>,
) -> Result<usize, UsbError> {
    let Some(position) = ctrl.slots.iter().position(|s| s.slot == slot) else {
        return Err(UsbError::NoDevice);
    };
    if ctrl.slots[position].failed || ctrl.command_fault.is_some()
        || !ctrl.port_connection_valid(ctrl.slots[position].port)
    {
        return Err(UsbError::NoDevice);
    }
    let len = data.as_ref().map_or(0, |buf| buf.len());
    if len > 4096 {
        return Err(UsbError::Unsupported);
    }
    let dir_in = bm & 0x80 != 0;
    let mut dma = None;
    if let Some(buf) = data.as_ref().filter(|buf| !buf.is_empty()) {
        let mut buffer = OwnedDma::allocate(ctrl.ac64, len).ok_or(UsbError::NoMemory)?;
        if !dir_in {
            buffer.0.as_mut_slice().copy_from_slice(buf);
        }
        dma = Some(buffer);
    }
    let mut ring = ctrl.slots[position].ep0.take().ok_or(UsbError::NoDevice)?;
    let result = control_transfer_raw(
        ctrl, slot, &mut ring, bm, request, value, index,
        dma.as_ref().map(|dma| (len, dma.phys())),
    );
    match result {
        Ok(n) if dir_in => {
            if let (Some(buf), Some(dma)) = (data.take(), dma.as_ref()) {
                buf[..n].copy_from_slice(&dma.0.as_slice()[..n]);
            }
        }
        Err(UsbError::Timeout) => {
            ctrl.slots[position].failed = true;
            ctrl.slots[position].pending_dma = dma.take();
        }
        Err(UsbError::Stall(_) | UsbError::Completion(_)) => {
            if !ctrl.recover_endpoint(slot, 1, &ring) {
                ctrl.slots[position].failed = true;
                ctrl.slots[position].pending_dma = dma.take();
            }
        }
        _ => {}
    }
    ctrl.slots[position].ep0 = Some(ring);
    result
}

/// Информация об endpoint из configuration descriptor.
#[derive(Clone, Copy)]
pub(crate) struct EndpointInfo {
    pub(crate) address: u8,
    pub(crate) max_packet: u16,
    pub(crate) interval: u8,
    pub(crate) attributes: u8,
    /// `bMaxBurst` из SuperSpeed Endpoint Companion (0 для USB 2.0).
    ///
    /// Без него контроллер считает, что за один transfer уходит один пакет,
    /// и bulk на USB3 работает в разы медленнее нормы (а на части
    /// контроллеров — не работает вовсе).
    max_burst: u8,
}

impl EndpointInfo {
    /// Device Context Index: номер endpoint * 2 + направление (IN = 1).
    fn dci(&self) -> u8 {
        ((self.address & 0x0F) << 1) | ((self.address >> 7) & 1)
    }

    fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }
}

/// Разобранный интерфейс конфигурации.
#[derive(Clone, Copy)]
pub(crate) struct InterfaceInfo {
    pub(crate) number: u8,
    pub(crate) class: u8,
    pub(crate) subclass: u8,
    pub(crate) protocol: u8,
    pub(crate) in_ep: Option<EndpointInfo>,
    pub(crate) out_ep: Option<EndpointInfo>,
}

/// Разбирает configuration descriptor на интерфейсы с их endpoints.
///
/// Общий для xHCI, UHCI и EHCI: раскладка дескрипторов одинаковая, а
/// дублировать разбор в каждом контроллере — гарантированные расхождения.
pub(crate) fn parse_interfaces(config: &[u8], out: &mut Vec<InterfaceInfo>) {
    let mut current: Option<InterfaceInfo> = None;
    let mut offset = 0usize;
    // Направление последнего разобранного endpoint: SuperSpeed companion
    // (тип 0x30) относится именно к нему и идёт сразу за ним.
    let mut last_endpoint_in: Option<bool> = None;

    while offset + 2 <= config.len() {
        let len = config[offset] as usize;
        let dtype = config[offset + 1];
        if len < 2 || offset + len > config.len() {
            break;
        }

        match dtype {
            4 if len >= 9 => {
                if let Some(iface) = current.take() {
                    out.push(iface);
                }
                current = Some(InterfaceInfo {
                    number: config[offset + 2],
                    class: config[offset + 5],
                    subclass: config[offset + 6],
                    protocol: config[offset + 7],
                    in_ep: None,
                    out_ep: None,
                });
                last_endpoint_in = None;
            }
            // SuperSpeed Endpoint Companion: bMaxBurst сразу после endpoint.
            0x30 if len >= 6 => {
                if let (Some(iface), Some(is_in)) = (current.as_mut(), last_endpoint_in) {
                    let burst = config[offset + 2];
                    let slot = if is_in { iface.in_ep.as_mut() } else { iface.out_ep.as_mut() };
                    if let Some(ep) = slot {
                        ep.max_burst = burst;
                    }
                }
            }
            5 if len >= 7 => {
                if let Some(iface) = current.as_mut() {
                    let info = EndpointInfo {
                        address: config[offset + 2],
                        attributes: config[offset + 3],
                        max_packet: u16::from_le_bytes([config[offset + 4], config[offset + 5]])
                            & 0x07FF,
                        interval: config[offset + 6],
                        max_burst: 0,
                    };
                    // bits 0-1: 0 = control, 1 = isochronous, 2 = bulk,
                    // 3 = interrupt.
                    match info.attributes & 0x03 {
                        2 | 3 => {
                            if info.is_in() {
                                if iface.in_ep.is_none() {
                                    iface.in_ep = Some(info);
                                    last_endpoint_in = Some(true);
                                }
                            } else if iface.out_ep.is_none() {
                                iface.out_ep = Some(info);
                                last_endpoint_in = Some(false);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        offset += len;
    }

    if let Some(iface) = current.take() {
        out.push(iface);
    }
}

/// Boot-клавиатура: HID boot interface с interrupt IN endpoint.
fn find_keyboard_interface(interfaces: &[InterfaceInfo]) -> Option<InterfaceInfo> {
    interfaces.iter().copied().find(|i| {
        i.class == 3
            && i.protocol <= 1
            && (i.subclass == 1 || i.protocol == 1)
            && i.in_ep.map_or(false, |e| e.attributes & 0x03 == 3)
    })
}

/// Есть ли у устройства интерфейс UAS (class 8, subclass 6, protocol 0x62).
///
/// UAS мы не поддерживаем: он требует другого транспорта (USB Attached SCSI),
/// а не Bulk-Only. Но отличить «устройство не найдено» от «устройство есть,
/// но говорит на UAS» важно: иначе флешка просто исчезает без объяснения.
pub(crate) fn has_uas_interface(interfaces: &[InterfaceInfo]) -> bool {
    interfaces
        .iter()
        .any(|i| i.class == 8 && i.subclass == 6 && i.protocol == 0x62)
}

/// USB Mass Storage, Bulk-Only Transport: class 8, subclass 6, protocol 0x50.
pub(crate) fn find_storage_interface(interfaces: &[InterfaceInfo]) -> Option<InterfaceInfo> {
    interfaces.iter().copied().find(|i| {
        i.class == 8
            && i.subclass == 6
            && i.protocol == 0x50
            && i.in_ep.map_or(false, |e| e.attributes & 0x03 == 2)
            && i.out_ep.map_or(false, |e| e.attributes & 0x03 == 2)
    })
}

/// Заполняет input context для Address Device (slot + EP0).
unsafe fn fill_address_context(
    in_virt: u64,
    stride: u64,
    speed: u32,
    port: u8,
    max_packet: u16,
    ep0_phys: u64,
) {
    // Input Control Context: add slot (bit 0) + EP0 (bit 1)
    wr32(in_virt + 0x04, 0x3);

    // Slot Context (0x20)
    wr32(in_virt + stride, (speed << 20) | (1 << 27));
    wr32(in_virt + stride + 4, (port as u32) << 16);

    // EP0 Context (0x40)
    let ep0 = in_virt + 2 * stride;
    wr32(ep0 + 0x00, 0);
    wr32(ep0 + 0x04, (3 << 1) | (4 << 3) | ((max_packet as u32) << 16));
    wr32(ep0 + 0x08, (ep0_phys as u32) | 1);
    wr32(ep0 + 0x0C, (ep0_phys >> 32) as u32);
    wr32(ep0 + 0x10, 8);
}

/// Описание endpoint для Configure Endpoint.
struct EpConfig {
    dci: u8,
    ep_type: u32,
    max_packet: u16,
    interval: u8,
    ring_phys: u64,
    /// `bMaxBurst` для SuperSpeed (0 для USB 2.0).
    max_burst: u8,
}

/// Configure Endpoint для набора endpoint'ов (клавиатура, bulk storage).
unsafe fn configure_endpoints(
    ctrl: &mut Controller,
    slot: u8,
    speed: u32,
    port: u8,
    eps: &[EpConfig],
) -> bool {
    if eps.is_empty() {
        return true;
    }
    let Some(input) = OwnedDma::allocate(ctrl.ac64, 4096) else {
        return false;
    };
    let in_virt = input.virt();

    let mut add_flags: u32 = 1; // bit 0 = slot context
    let mut max_dci = 0u8;
    for ep in eps {
        add_flags |= 1u32 << ep.dci;
        max_dci = max_dci.max(ep.dci);
    }
    wr32(in_virt + 0x04, add_flags);

    // Slot Context: context entries = максимальный DCI
    let slot_ctx = in_virt + ctrl.context_stride;
    wr32(slot_ctx, (speed << 20) | ((max_dci as u32) << 27));
    wr32(slot_ctx + 4, (port as u32) << 16);

    for ep in eps {
        let ctx = slot_ctx + (ep.dci as u64) * ctrl.context_stride;
        // Dword 0: interval (bits 16-23). Dword 1: CErr=3 (bits 1-2),
        // EP type (bits 3-5), MaxPacketSize (bits 16-31).
        wr32(ctx + 0x00, (ep.interval as u32) << 16);
        wr32(
            ctx + 0x04,
            (3 << 1)
                | (ep.ep_type << 3)
                // MaxBurstSize (биты 8-15): без него USB3-supervision
                // отправляет один пакет за transfer вместо целой серии.
                | ((ep.max_burst as u32) << 8)
                | ((ep.max_packet as u32) << 16),
        );
        wr32(ctx + 0x08, (ep.ring_phys as u32) | 1);
        wr32(ctx + 0x0C, (ep.ring_phys >> 32) as u32);
        // Средняя длина TRB: 8 для interrupt, 1024 для bulk.
        let avg_trb = if ep.ep_type == EP_TYPE_BULK_IN || ep.ep_type == EP_TYPE_BULK_OUT {
            1024
        } else {
            8
        };
        wr32(ctx + 0x10, avg_trb);
    }

    match ctrl.context_command(input, TRB_CONFIGURE_ENDPOINT, slot) {
        Some(event) => event.completion_code() == CC_SUCCESS,
        None => false,
    }
}

impl Controller {
    /// Вернуть endpoint в рабочее состояние после сбойной передачи.
    ///
    /// Без этого сбой передачи может оставить endpoint в состоянии Halted.
    /// Восстановление endpoint не определяет причину исходного I/O error.
    ///
    /// Reset Endpoint takes a Halted endpoint to Stopped. Set Dequeue
    /// discards the failed TD, and the next doorbell restarts the endpoint.
    unsafe fn recover_endpoint(&mut self, slot: u8, dci: u8, ring: &Ring) -> bool {
        let Some(context) = self.slots.iter().find(|s| s.slot == slot).and_then(|s| s.context.as_ref()) else {
            return false;
        };
        let state = rd32(context.virt() + self.context_stride * dci as u64) & 7;
        let dequeue = ring.phys + ring.index as u64 * TRB_SIZE as u64;
        let dcs = ring.cycle as u64;

        let stop = match state {
            1 => Some(TRB_STOP_ENDPOINT), // Running
            2 => Some(TRB_RESET_ENDPOINT), // Halted
            3 | 4 => None, // Stopped or Error
            _ => return false,
        };
        for (trb_type, param) in stop.into_iter().map(|cmd| (cmd, 0))
            .chain(core::iter::once((TRB_SET_TR_DEQUEUE, dequeue | dcs)))
        {
            let cc = self.command_full(param, trb_type, slot, dci).map(|e| e.completion_code());
            if cc != Some(CC_SUCCESS) {
                println!("[xHCI] slot {} dci {}: recovery command {} failed (cc={:?})", slot, dci, trb_type, cc);
                return false;
            }
        }
        true
    }

    /// Сброс порта. Возвращает скорость (PORTSC bits 10-13).
    unsafe fn reset_port(&mut self, port: u8) -> Option<u32> {
        let reg = self.port_reg(port);
        let portsc = rd32(reg);
        if portsc & PORTSC_CCS == 0 {
            return None;
        }

        if portsc & PORTSC_PP == 0 {
            self.port_write(port, (portsc & !PORTSC_RW1C) | PORTSC_PP);
            delay(20_000);
        }

        // PR is the normal port reset (including USB3 hot reset). WPR is
        // the USB3 warm reset fallback; both waits are bounded.
        for attempt in 0..2 {
            let reset_bit = if attempt == 0 { PORTSC_PR } else { PORTSC_WPR };
            let change_bit = if attempt == 0 { PORTSC_PRC } else { PORTSC_WRC };
            let portsc = rd32(reg);
            self.port_write(
                port,
                (portsc & !(PORTSC_RW1C | PORTSC_PR | PORTSC_WPR)) | reset_bit,
            );

            // Ожидание по времени: итерации не единица времени, а порт
            // сбрасывается от единиц до сотен миллисекунд в зависимости
            // от устройства и контроллера.
            let mut deadline = deadline_ms(PORT_RESET_TIMEOUT_MS);
            let mut completed = false;
            loop {
                let value = rd32(reg);
                if value & PORTSC_CCS == 0 {
                    return None;
                }
                if value & PORTSC_CSC != 0 {
                    // Let the next hotplug poll consume this change.
                    return None;
                }
                if value & reset_bit == 0 && value & (change_bit | PORTSC_PED) != 0 {
                    completed = true;
                    break;
                }
                if deadline.expired() {
                    break;
                }
                core::hint::spin_loop();
            }

            if completed {
                let value = rd32(reg);
                if value & PORTSC_CSC != 0 {
                    return None;
                }
                if value & PORTSC_RW1C != 0 {
                    self.port_write(port, value & !(PORTSC_PR | PORTSC_WPR));
                }
                if value & PORTSC_PED != 0 {
                    // USB reset recovery: do not issue SET_ADDRESS on the
                    // same port immediately after observing reset complete.
                    if !self.settle_connection(port, PORT_RESET_RECOVERY_MS) {
                        return None;
                    }
                    let ready = rd32(reg);
                    if ready & (PORTSC_CCS | PORTSC_PED | PORTSC_CSC) == (PORTSC_CCS | PORTSC_PED) {
                        return Some((ready >> PORTSC_SPEED_SHIFT) & 0xF);
                    }
                    return None;
                }
            }
        }

        None
    }
}

/// Evaluate Context: обновляет EP0 Max Packet Size после чтения
/// bMaxPacketSize0 из первых 8 байт device descriptor.
unsafe fn evaluate_ep0(
    ctrl: &mut Controller,
    slot: u8,
    speed: u32,
    port: u8,
    max_packet: u16,
    ep0_phys: u64,
) -> bool {
    let Some(input) = OwnedDma::allocate(ctrl.ac64, 4096) else {
        return false;
    };
    let in_virt = input.virt();
    let stride = ctrl.context_stride;

    wr32(in_virt + 0x04, 0x3); // slot + EP0
    wr32(in_virt + stride, (speed << 20) | (1 << 27));
    wr32(in_virt + stride + 4, (port as u32) << 16);

    let ep0 = in_virt + 2 * stride;
    wr32(ep0 + 0x04, (3 << 1) | (4 << 3) | ((max_packet as u32) << 16));
    wr32(ep0 + 0x08, (ep0_phys as u32) | 1);
    wr32(ep0 + 0x0C, (ep0_phys >> 32) as u32);
    wr32(ep0 + 0x10, 8);

    match ctrl.context_command(input, TRB_EVALUATE_CONTEXT, slot) {
        Some(event) => event.completion_code() == CC_SUCCESS,
        None => false,
    }
}

/// Перечисляет устройство на порту: регистрирует его в реестре и настраивает
/// class-specific endpoints (HID keyboard, mass storage).
unsafe fn enumerate_device(
    ctrl: &mut Controller,
    controller_index: usize,
    port: u8,
    speed: u32,
) {
    if !ctrl.port_connection_valid(port) {
        return;
    }
    let Some(event) = ctrl.command(0, TRB_ENABLE_SLOT, 0) else {
        println!("[xHCI] port {}: Enable Slot timeout", port);
        return;
    };
    if event.completion_code() != CC_SUCCESS {
        println!("[xHCI] port {}: Enable Slot failed (cc={})", port, event.completion_code());
        return;
    }
    let slot = event.slot();
    if slot == 0 {
        return;
    }
    ctrl.slots.push(SlotState {
        slot, port, speed, ep0: None, context: None, pending_dma: None, failed: false,
    });
    // Enable Slot waits while dispatching port events. The reset and speed
    // belong to the old connection if this port changed during that wait.
    if ctrl.port_connection_valid(port) {
        enumerate_slot(ctrl, controller_index, port, speed, slot);
    }
    if !ctrl.devices.iter().any(|d| d.slot == slot) || !ctrl.port_connection_valid(port) {
        ctrl.disable_slot(slot);
    }
}

unsafe fn enumerate_slot(ctrl: &mut Controller, controller_index: usize, port: u8, speed: u32, slot: u8) {
    let Some(context) = OwnedDma::allocate(ctrl.ac64, 4096) else { return };
    let Some(mut ep0) = Ring::new(ctrl.ac64) else { return };
    let Some(input) = OwnedDma::allocate(ctrl.ac64, 4096) else { return };
    if !ctrl.port_connection_valid(port) { return; }
    ep0.init_link();
    let ep0_phys = ep0.phys;

    // DCBAA[slot] → device context
    wr64(ctrl.dcbaa_virt + (slot as u64) * 8, context.phys());
    let state = ctrl.slots.last_mut().unwrap();
    state.context = Some(context);
    state.ep0 = Some(ep0);

    let max_packet = ep0_max_packet(speed);
    fill_address_context(input.virt(), ctrl.context_stride, speed, port, max_packet, ep0_phys);

    let Some(event) = ctrl.context_command(input, TRB_ADDRESS_DEVICE, slot) else {
        println!("[xHCI] slot {}: Address Device timeout", slot);
        return;
    };
    if event.completion_code() != CC_SUCCESS {
        println!("[xHCI] slot {}: Address Device failed (cc={})", slot, event.completion_code());
        return;
    }
    if !ctrl.settle_connection(port, SET_ADDRESS_RECOVERY_MS) {
        return;
    }

    // Первые 8 байт device descriptor: bMaxPacketSize0 лежит в offset 7.
    let mut short = [0u8; 8];
    if slot_control(ctrl, slot, 0x80, 6, 0x0100, 0, Some(&mut short)) != Ok(short.len()) {
        println!("[xHCI] slot {}: GET_DESCRIPTOR(device, 8) failed", slot);
        return;
    }
    // bMaxPacketSize0 — это степень двойки: 8, 16, 32, 64 (USB 2.0) или
    // 512 (USB 3.x). Раньше диапазон был 8..=64, поэтому 512 отбрасывался,
    // и Evaluate Context никогда не применял правильный размер на USB3.
    let device_max_packet = match (speed, short[7]) {
        (SPEED_SUPER, 9) => 512,
        (SPEED_FULL, size @ (8 | 16 | 32 | 64)) => size as u16,
        // Недопустимое значение (в том числе 0 у некоторых эмуляторов):
        // оставляем размер, вычисленный по скорости.
        _ => max_packet,
    };
    if device_max_packet != max_packet {
        // Evaluate Context применяет новый размер в контроллере.
        if !evaluate_ep0(ctrl, slot, speed, port, device_max_packet, ep0_phys) {
            println!(
                "[xHCI] slot {}: Evaluate Context failed, keeping EP0 mps={}",
                slot, max_packet
            );
        }
    }

    // Device descriptor (18 bytes)
    let mut device = [0u8; 18];
    if slot_control(ctrl, slot, 0x80, 6, 0x0100, 0, Some(&mut device)) != Ok(device.len()) {
        println!("[xHCI] slot {}: GET_DESCRIPTOR(device) failed", slot);
        return;
    }
    let vendor = u16::from_le_bytes([device[8], device[9]]);
    let product = u16::from_le_bytes([device[10], device[11]]);
    if device[17] == 0 {
        return;
    }

    // Configuration descriptor: сначала 9 байт, затем целиком.
    let mut header = [0u8; 9];
    if slot_control(ctrl, slot, 0x80, 6, 0x0200, 0, Some(&mut header)) != Ok(header.len()) {
        println!("[xHCI] slot {}: GET_DESCRIPTOR(config header) failed", slot);
        return;
    }
    let total = u16::from_le_bytes([header[2], header[3]]) as usize;
    if total < 9 || total > 4096 {
        println!("[xHCI] slot {}: config descriptor length {} is invalid", slot, total);
        return;
    }
    // Раньше буфер был ограничен 512 байтами: составные устройства и
    // несколько интерфейсов в него не влезали.
    let mut config = alloc::vec![0u8; total];
    if slot_control(ctrl, slot, 0x80, 6, 0x0200, 0, Some(&mut config)) != Ok(total) {
        println!("[xHCI] slot {}: GET_DESCRIPTOR(config) failed", slot);
        return;
    }
    let config_value = config[5];

    let mut interfaces = Vec::new();
    parse_interfaces(&config, &mut interfaces);

    // SET_CONFIGURATION
    if slot_control(ctrl, slot, 0x00, 9, config_value as u16, 0, None).is_err() {
        println!("[xHCI] slot {}: SET_CONFIGURATION failed", slot);
        return;
    }

    let keyboard = find_keyboard_interface(&interfaces);
    let storage = find_storage_interface(&interfaces);

    let mut kind = "unsupported";
    if let Some(interface) = keyboard {
        if !setup_keyboard(ctrl, slot, speed, port, &interface) {
            return;
        }
        kind = "keyboard";
    }
    if kind == "unsupported" {
        if let Some(interface) = storage {
            if !setup_storage(ctrl, slot, speed, port, vendor, product, &interface) {
                return;
            }
            kind = "storage";
        } else if has_uas_interface(&interfaces) {
            // UAS-накопитель: интерфейс class 8 есть, но говорит он на
            // USB Attached SCSI, а не на Bulk-Only. Молча пропускать нельзя —
            // «флешка не найдена» без причины невозможно отладить.
            kind = "uas";
            println!(
                "[xHCI] slot {}: device speaks UAS (protocol 0x62), Bulk-Only is not supported",
                slot
            );
        }
    }

    let (class, subclass, protocol) = match keyboard {
        Some(i) => (i.class, i.subclass, i.protocol),
        None => match storage {
            Some(i) => (i.class, i.subclass, i.protocol),
            None => (device[4], device[5], device[6]),
        },
    };

    println!(
        "[xHCI] slot {}: {:04x}:{:04x} class {:02x}/{:02x}/{:02x} -> {}{}",
        slot,
        vendor,
        product,
        class,
        subclass,
        protocol,
        kind,
        if kind == "unsupported" {
            alloc::format!(" ({} interface(s), none supported)", interfaces.len())
        } else {
            String::new()
        }
    );

    ctrl.devices.push(UsbDeviceInfo {
        controller: controller_index,
        slot,
        port,
        speed,
        vendor,
        product,
        class,
        subclass,
        protocol,
        kind,
    });
}

/// Настраивает interrupt IN endpoint boot-клавиатуры и запускает опрос.
unsafe fn setup_keyboard(
    ctrl: &mut Controller,
    slot: u8,
    speed: u32,
    port: u8,
    interface: &InterfaceInfo,
) -> bool {
    let Some(endpoint) = interface.in_ep else {
        return false;
    };

    // HID boot protocol + idle rate 0 (report only on change)
    let _ = slot_control(ctrl, slot, 0x21, 0x0B, 0, interface.number as u16, None);
    let _ = slot_control(ctrl, slot, 0x21, 0x0A, 0, interface.number as u16, None);

    let Some(mut ring) = Ring::new(ctrl.ac64) else {
        return false;
    };
    ring.init_link();
    // Boot-отчёт всегда 8 байт; буфер с запасом на случай большего
    // wMaxPacketSize (некоторые устройства объявляют 64).
    let report_len: u16 = 8;
    let Some(report) = OwnedDma::allocate(ctrl.ac64, 64) else {
        return false;
    };

    let dci = endpoint.dci();
    let config = [EpConfig {
        dci,
        ep_type: EP_TYPE_INTERRUPT_IN,
        max_packet: endpoint.max_packet,
        interval: endpoint.interval,
        ring_phys: ring.phys,
        max_burst: endpoint.max_burst,
    }];
    if !configure_endpoints(ctrl, slot, speed, port, &config) {
        if ctrl.command_fault.is_some() {
            ctrl.command_rings.push(ring);
        }
        println!("[xHCI] slot {}: Configure Endpoint (interrupt IN) failed", slot);
        return false;
    }

    // Первый interrupt IN transfer.
    let connected = ctrl.port_connection_valid(port);
    if connected {
        ring.push(report.phys(), report_len as u32, (TRB_NORMAL << 10) | (1 << 5));
        ctrl.doorbell(slot, dci as u32);
    }

    // Configure Endpoint succeeded; keep its ring until Disable Slot, even
    // if the port changed while the command was in flight.
    ctrl.keys.push(HidKeyboard {
        slot,
        dci,
        ring,
        report,
        max_packet: report_len,
        pending: connected,
        reports: 0,
    });
    if !connected { return false; }

    println!(
        "[xHCI] HID keyboard ready: slot {} port {} ep=0x{:02x} mps={} interval={}",
        slot, port, endpoint.address, endpoint.max_packet, endpoint.interval
    );
    true
}

/// Настраивает bulk IN/OUT endpoints USB mass storage (BOT).
unsafe fn setup_storage(
    ctrl: &mut Controller,
    slot: u8,
    speed: u32,
    port: u8,
    vendor: u16,
    product: u16,
    interface: &InterfaceInfo,
) -> bool {
    let (Some(in_ep), Some(out_ep)) = (interface.in_ep, interface.out_ep) else {
        return false;
    };

    let Some(mut in_ring) = Ring::new(ctrl.ac64) else {
        return false;
    };
    in_ring.init_link();
    let Some(mut out_ring) = Ring::new(ctrl.ac64) else {
        return false;
    };
    out_ring.init_link();

    let configs = [
        EpConfig {
            dci: in_ep.dci(),
            ep_type: EP_TYPE_BULK_IN,
            max_packet: in_ep.max_packet,
            interval: 0,
            ring_phys: in_ring.phys,
            max_burst: in_ep.max_burst,
        },
        EpConfig {
            dci: out_ep.dci(),
            ep_type: EP_TYPE_BULK_OUT,
            max_packet: out_ep.max_packet,
            interval: 0,
            ring_phys: out_ring.phys,
            max_burst: out_ep.max_burst,
        },
    ];
    if !configure_endpoints(ctrl, slot, speed, port, &configs) {
        if ctrl.command_fault.is_some() {
            ctrl.command_rings.extend([in_ring, out_ring]);
        }
        println!("[xHCI] slot {}: Configure Endpoint (bulk) failed", slot);
        return false;
    }

    // За один transfer уходит целая серия пакетов: (burst+1) пакетов.
    let burst_payload = (in_ep.max_packet as usize).max(64) * (in_ep.max_burst as usize + 1);
    let max_transfer = MAX_BULK_CHUNK.min(burst_payload.max(512) * 16);
    ctrl.storage.push(StorageDevice {
        connection: super::next_connection(),
        slot,
        port,
        speed,
        max_burst: in_ep.max_burst,
        vendor,
        product,
        interface: interface.number,
        in_address: in_ep.address,
        out_address: out_ep.address,
        in_ep: BulkEndpoint {
            dci: in_ep.dci(),
            max_packet: in_ep.max_packet,
            ring: Some(in_ring),
        },
        out_ep: BulkEndpoint {
            dci: out_ep.dci(),
            max_packet: out_ep.max_packet,
            ring: Some(out_ring),
        },
        max_transfer,
    });

    println!(
        "[xHCI] mass storage ready: slot {} port {} iface {} bulk in=0x{:02x}/{} out=0x{:02x}/{} (chunk {})",
        slot, port, interface.number,
        in_ep.address, in_ep.max_packet,
        out_ep.address, out_ep.max_packet,
        max_transfer
    );
    true
}

static XHCI: Controllers<Controller> = Controllers::new();

/// Есть ли хотя бы один инициализированный контроллер.
pub fn controller_count() -> usize {
    XHCI.take().map_or(0, |hosts| hosts.len())
}

/// Опрашивает event ring всех контроллеров и разбирает события.
/// Вызывается из `keyboard::poll_key()` и из shell idle path.
pub fn poll_events() {
    let mut controllers = match XHCI.take() {
        Some(guard) => guard,
        None => return,
    };

    for ctrl in controllers.iter_mut() {
        unsafe { ctrl.drain_events() };
    }
}

/// Совместимость: опрос клавиатуры = опрос всех событий.
pub fn poll_keyboard() {
    poll_events();
}

/// Перечисляет все порты всех контроллеров (вызывается после `timer::init()`).
///
/// Раньше перечисление было «одноразовым» и происходило при первом опросе
/// клавиатуры: USB-накопитель до этого не существовал, а зависший порт
/// блокировал shell. Теперь enumeration явный.
pub fn enumerate_now() {
    let mut controllers = match XHCI.take() {
        Some(guard) => guard,
        None => {
            println!("[xHCI] enumeration skipped: controller is busy");
            return;
        }
    };

    if controllers.is_empty() {
        return;
    }

    println!("[xHCI] enumerating ports...");
    for index in 0..controllers.len() {
        if controllers[index].enumerated {
            continue;
        }
        controllers[index].enumerated = true;
        unsafe { enumerate_ports(&mut controllers[index], index) };
    }

    let (devices, keyboards) = controllers
        .iter()
        .fold((0, 0), |(d, k), c| (d + c.devices.len(), k + c.keys.len()));
    println!(
        "[xHCI] enumeration done: {} device(s), {} keyboard(s)",
        devices, keyboards
    );
}

/// Убрать состояние порта: устройства, клавиатуры, накопители и слоты.
///
/// Клавиатуры и накопители адресуются слотом, поэтому сначала собираем
/// слоты этого порта, иначе состояние останется висеть на несуществующем
/// устройстве и чтение будет падать с `NoDevice`.
unsafe fn remove_port_devices(ctrl: &mut Controller, port: u8) {
    let slots: Vec<u8> = ctrl
        .slots
        .iter()
        .filter(|d| d.port == port)
        .map(|d| d.slot)
        .collect();
    for slot in slots {
        ctrl.disable_slot(slot);
    }
}

/// Обработать изменения на корневых портах (hotplug).
///
/// Откладывает опрос, если контроллеры уже обрабатывают передачу.
pub fn poll_hotplug() -> (usize, usize) {
    let (added, removed) = {
        let mut controllers = match XHCI.take() {
            Some(guard) => guard,
            None => return (0, 0),
        };

        let mut added = 0usize;
        let mut removed = 0usize;

        for index in 0..controllers.len() {
            let ctrl = &mut controllers[index];
            for port in 1..=ctrl.max_ports {
                if ctrl.command_fault.is_some() {
                    break;
                }
                let portsc = unsafe { rd32(ctrl.port_reg(port)) };
                // CSC — write-1-to-clear, и его успевает снять обработчик
                // событий. Поэтому состояние сверяем по факту: подключён ли
                // порт сейчас и знаем ли мы об устройстве на нём. Лишние
                // 15 MMIO-чтений раз в 500 мс дешевле пропущенной флешки.
                let connected_now = portsc & PORTSC_CCS != 0;
                let known = ctrl.devices.iter().any(|d| d.port == port);
                let failed = ctrl.slots.iter().any(|s| s.port == port && s.failed);
                let idx = port as usize;
                let csc = portsc & PORTSC_CSC != 0 || ctrl.connection_changed[idx];
                ctrl.connection_changed[idx] = false;
                if !csc && !failed && connected_now == known {
                    continue;
                }
                // Acknowledge only what was sampled, not a later disconnect.
                unsafe { ctrl.port_write(port, portsc & !(PORTSC_PR | PORTSC_WPR)) };
                if csc {
                    ctrl.port_fail[idx] = 0;
                }
                if known && (!connected_now || csc || failed) {
                    unsafe { remove_port_devices(ctrl, port) };
                    println!("[xHCI] hotplug: port {} {} (ctrl{})", port,
                        if failed { "removed after transfer failure" }
                        else if connected_now { "previous connection invalidated by CSC" }
                        else { "disconnected" }, index);
                    removed += 1;
                    if failed && !csc {
                        ctrl.port_fail[idx] = 1;
                    }
                }

                if connected_now {
                    if ctrl.command_fault.is_some() || ctrl.port_fail[idx] > 0
                        || !unsafe { ctrl.port_connection_valid(port) }
                    {
                        // Уже пробовали и не вышло: не блокируем ввод
                        // повторами каждые полсекунды.
                        continue;
                    }
                    match unsafe { ctrl.reset_port(port) } {
                        Some(speed) => {
                            crate::println!(
                                "[xHCI] hotplug: port {} connected (speed {} = {})",
                                port,
                                speed,
                                speed_name(speed)
                            );
                            unsafe { enumerate_device(ctrl, index, port, speed) };
                            if ctrl.devices.iter().any(|d| d.port == port) {
                                added += 1;
                            } else {
                                ctrl.port_fail[idx] = 1;
                                if ctrl.command_fault.is_none() {
                                    println!("[xHCI] ctrl{} port {}: enumeration failed — not retrying until replug", index, port);
                                }
                            }
                        }
                        None => {
                            ctrl.port_fail[idx] = 1;
                            crate::println!("[xHCI] hotplug: port {} reset failed", port);
                        }
                    }
                }
            }
            if ctrl.command_fault.is_some() {
                // Do this even if the command timed out on the last port;
                // refresh the block registry on this poll, not the next one.
                // Keep all controller-owned DMA intact.
                removed += ctrl.devices.len();
                if !ctrl.devices.is_empty() {
                    println!("[xHCI] ctrl{}: {} device(s) unavailable after controller quarantine; DMA retained until reboot", index, ctrl.devices.len());
                }
                ctrl.devices.clear();
                for key in &mut ctrl.keys { key.pending = false; }
            }
        }

        (added, removed)
    };

    (added, removed)
}

/// Сбросить счётчики неудачных перечислений, чтобы `diag usb retry` мог
/// повторить попытку не дожидаясь переподключения устройства.
pub fn retry_failed() -> usize {
    let mut controllers = match XHCI.take() {
        Some(guard) => guard,
        None => return 0,
    };
    let mut cleared = 0usize;
    for ctrl in controllers.iter_mut() {
        if ctrl.command_fault.is_some() { continue; }
        for fail in ctrl.port_fail.iter_mut() {
            if *fail != 0 {
                *fail = 0;
                cleared += 1;
            }
        }
    }
    cleared
}

/// Persistent diagnostic snapshot, also available after the device list is gone.
pub fn command_faults() -> Vec<(usize, String)> {
    let Some(hosts) = XHCI.take() else { return Vec::new() };
    hosts.iter().enumerate()
        .filter_map(|(index, ctrl)| ctrl.command_fault.map(|fault| (index, fault.summary())))
        .collect()
}

/// Расширенные возможности контроллера (xECP), нужные для диагностики.
#[derive(Clone, Default)]
pub struct ExtendedCaps {
    /// Смещение xECP от базы MMIO (0 — расширенных возможностей нет).
    pub xecp_offset: u32,
    /// Найден ли USB Legacy Support и остался ли он за BIOS.
    pub legacy_support: bool,
    pub bios_owned: bool,
    pub os_owned: bool,
    /// Протоколы: `(major, minor, port_from, port_count, name)`.
    pub protocols: Vec<(u8, u8, u8, u8, String)>,
}

/// Разобрать xECP и запомнить протоколы портов.
///
/// Зачем: номер порта сам по себе ничего не говорит, а `PORTSC` для USB2 и
/// USB3 портов имеет разные значения PSI. Без этой таблицы `diag usb`
/// показывал `speed 0 (unknown)` и нельзя было понять, в какой половине
/// списка портов вообще ждать флешку.
pub fn extended_caps(controller: usize) -> Option<ExtendedCaps> {
    let controllers = XHCI.take()?;
    let ctrl = controllers.get(controller)?;
    Some(ctrl.extended.clone())
}

/// Состояние корневого порта для диагностики.
pub struct PortStatus {
    pub controller: usize,
    pub port: u8,
    /// Сырое значение PORTSC.
    pub portsc: u32,
    pub speed: u32,
    pub connected: bool,
    pub enabled: bool,
    pub powered: bool,
    /// Что удалось перечислить на этом порту: `(vendor, product, kind)`.
    pub device: Option<(u16, u16, &'static str)>,
}

/// Снимок корневых портов всех контроллеров.
///
/// Нужен для разбора «флешка не появилась» на реальной машине: видно, какие
/// порты вообще видят подключение, какую скорость отдают и что было
/// перечислено. Без этого остаётся только гадать по общему логу.
pub fn ports() -> Vec<PortStatus> {
    let controllers = match XHCI.take() {
        Some(guard) => guard,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    for (index, ctrl) in controllers.iter().enumerate() {
        for port in 1..=ctrl.max_ports {
            let portsc = unsafe { rd32(ctrl.port_reg(port)) };
            let speed = (portsc >> PORTSC_SPEED_SHIFT) & 0xF;
            let device = ctrl
                .devices
                .iter()
                .find(|d| d.port == port)
                .map(|d| (d.vendor, d.product, d.kind));
            out.push(PortStatus {
                controller: index,
                port,
                portsc,
                speed,
                connected: portsc & PORTSC_CCS != 0,
                enabled: portsc & PORTSC_PED != 0,
                powered: portsc & PORTSC_PP != 0,
                device,
            });
        }
    }
    out
}

/// Все найденные устройства (для `diag usb`).
pub fn devices() -> Vec<UsbDeviceInfo> {
    let Some(hosts) = XHCI.take() else { return Vec::new() };
    hosts.iter()
        .flat_map(|ctrl| ctrl.devices.iter().cloned())
        .collect()
}

/// Mass storage устройства, готовые к использованию.
pub fn storage_devices() -> Option<Vec<StorageInfo>> {
    let mut result = Vec::new();
    for (index, ctrl) in XHCI.take()?.iter().enumerate() {
        if ctrl.command_fault.is_some() { continue; }
        for dev in &ctrl.storage {
            if !ctrl.slots.iter().any(|s| s.slot == dev.slot && !s.failed) { continue; }
            result.push(StorageInfo {
                connection: dev.connection,
                host: crate::drivers::usb::UsbHost::Xhci,
                controller: index,
                slot: dev.slot,
                port: dev.port,
                vendor: dev.vendor,
                product: dev.product,
                max_transfer: dev.max_transfer,
                speed: dev.speed,
                max_burst: dev.max_burst,
            });
        }
    }
    Some(result)
}

/// Control transfer к устройству по слоту.
pub fn control(
    controller: usize,
    slot: u8,
    bm: u8,
    request: u8,
    value: u16,
    index: u16,
    data: Option<&mut [u8]>,
) -> Result<usize, UsbError> {
    let mut controllers = XHCI.take().ok_or(UsbError::Busy)?;
    let Some(ctrl) = controllers.get_mut(controller) else {
        return Err(UsbError::NoDevice);
    };
    unsafe { slot_control(ctrl, slot, bm, request, value, index, data) }
}

/// Bulk transfer к устройству по слоту.
///
/// `dir_in` = true — чтение с устройства. Возвращает число фактически
/// переданных байт (может быть меньше `data.len()` при short packet).
pub fn bulk(
    controller: usize,
    slot: u8,
    connection: u64,
    dir_in: bool,
    data: &mut [u8],
    wait: BulkWait,
) -> Result<usize, UsbError> {
    if data.is_empty() {
        return Ok(0);
    }

    let mut controllers = XHCI.take().ok_or(UsbError::Busy)?;
    let Some(ctrl) = controllers.get_mut(controller) else {
        return Err(UsbError::NoDevice);
    };
    let Some(index) = ctrl.storage.iter().position(|d| d.slot == slot && d.connection == connection) else {
        return Err(UsbError::NoDevice);
    };
    if ctrl.command_fault.is_some() || !ctrl.slots.iter().any(|s| s.slot == slot && !s.failed) {
        return Err(UsbError::NoDevice);
    }

    let (dci, max_transfer) = {
        let dev = &mut ctrl.storage[index];
        (dev.endpoint(dir_in).dci, dev.max_transfer)
    };

    let mut done = 0usize;
    while done < data.len() {
        if !unsafe { ctrl.port_connection_valid(ctrl.storage[index].port) } {
            return Err(UsbError::NoDevice);
        }
        let chunk = (data.len() - done).min(max_transfer.max(512));
        let got = unsafe { bulk_chunk(ctrl, index, dir_in, dci, &mut data[done..done + chunk], wait) }?;
        done += got;
        // Короткий пакет означает конец transfer.
        if got < chunk {
            break;
        }
    }
    Ok(done)
}

/// Один bulk transfer (не больше `max_transfer`) через TRB Normal.
unsafe fn bulk_chunk(
    ctrl: &mut Controller,
    device_index: usize,
    dir_in: bool,
    dci: u8,
    data: &mut [u8],
    wait: BulkWait,
) -> Result<usize, UsbError> {
    let size = data.len().checked_mul(2).ok_or(UsbError::NoMemory)?;
    let Some(mut dma) = OwnedDma::allocate(ctrl.ac64, size) else {
        return Err(UsbError::NoMemory);
    };
    // A Normal TRB may not cross a 64 KiB boundary.
    let start = dma.phys();
    let room = 0x1_0000 - (start as usize & 0xffff);
    let offset = if room < data.len() { room } else { 0 };
    if !dir_in {
        dma.0.as_mut_slice()[offset..offset + data.len()].copy_from_slice(data);
    }
    let phys = start + offset as u64;

    let slot = ctrl.storage[device_index].slot;
    let Some(mut ring) = ctrl.storage[device_index].endpoint(dir_in).ring.take() else {
        return Err(UsbError::NoDevice);
    };

    let trb_control = (TRB_NORMAL << 10) | (1 << 5) | (1 << 2); // IOC | ISP
    let trb = ring.phys + ring.index as u64 * TRB_SIZE as u64;
    ring.push(phys, data.len() as u32, trb_control);
    ctrl.doorbell(slot, dci as u32);

    let event = ctrl.wait_transfer_event(slot, dci, trb, wait.timeout_ms(BULK_TIMEOUT_MS));
    let result = match event {
        Some((CC_SUCCESS | CC_SHORT_PACKET, residual)) => {
            let received = data.len().saturating_sub(residual);
            if dir_in && received > 0 {
                data[..received].copy_from_slice(&dma.0.as_slice()[offset..offset + received]);
            }
            Ok(received)
        }
        other => {
            println!("[xHCI] slot {} dci {}: bulk {} failed (cc={:?})", slot, dci,
                if dir_in { "IN" } else { "OUT" }, other.map(|(code, _)| code));
            // Don't replay a BOT phase. Hold the bounce buffer until the old
            // TD has been discarded, or until Disable Slot acknowledges it.
            if !ctrl.recover_endpoint(slot, dci, &ring) {
                let state = ctrl.slots.iter_mut().find(|s| s.slot == slot).unwrap();
                state.failed = true;
                state.pending_dma = Some(dma);
            }
            Err(match other {
                Some((CC_STALL, _)) => UsbError::Stall(CC_STALL),
                Some((code, _)) => UsbError::Completion(code),
                None => UsbError::Timeout,
            })
        }
    };
    ctrl.storage[device_index].endpoint(dir_in).ring = Some(ring);
    result
}

/// Bulk-Only Mass Storage Reset + ClearFeature(HALT) на обоих endpoint'ах.
///
/// Вызывается после STALL/timeout: без сброса BOT-сессия остаётся в
/// рассогласованном состоянии (CSW от предыдущей команды).
pub fn resolve_stall(controller: usize, slot: u8, connection: u64) -> Result<(), UsbError> {
    let mut controllers = XHCI.take().ok_or(UsbError::Busy)?;
    let Some(ctrl) = controllers.get_mut(controller) else {
        return Err(UsbError::NoDevice);
    };
    let Some(index) = ctrl.storage.iter().position(|d| d.slot == slot && d.connection == connection) else {
        return Err(UsbError::NoDevice);
    };
    let (interface, in_address, out_address) = {
        let dev = &ctrl.storage[index];
        if !unsafe { ctrl.port_connection_valid(dev.port) } {
            return Err(UsbError::NoDevice);
        }
        (dev.interface, dev.in_address, dev.out_address)
    };

    unsafe {
        slot_control(ctrl, slot, 0x21, 0xFF, 0, interface as u16, None)?;
        slot_control(ctrl, slot, 0x02, 1, 0, in_address as u16, None)?;
        slot_control(ctrl, slot, 0x02, 1, 0, out_address as u16, None)?;
    }
    Ok(())
}

/// Краткий статус для `diag keyboard`.
pub fn keyboard_status() -> String {
    let Some(controllers) = XHCI.take() else { return String::from("xHCI busy") };
    if controllers.is_empty() {
        return String::from("no xHCI controller");
    }

    let mut text = String::new();
    for (index, ctrl) in controllers.iter().enumerate() {
        if index > 0 {
            text.push_str("; ");
        }
        text.push_str(&alloc::format!(
            "ctrl{} {} keyboard(s)",
            index,
            ctrl.keys.len()
        ));
        if ctrl.command_fault.is_some() {
            text.push_str(" (controller quarantined; DMA retained until reboot)");
        }
        for keyboard in &ctrl.keys {
            text.push_str(&alloc::format!(
                " [slot {} dci {} reports {}, polling {}]",
                keyboard.slot, keyboard.dci, keyboard.reports,
                if keyboard.pending && ctrl.command_fault.is_none() { "on" } else { "off" }
            ));
        }
    }
    text
}

/// Разобрать xECP: список протоколов и статус legacy handoff.
unsafe fn parse_extended_caps(mmio: u64, hccparams1: u32) -> ExtendedCaps {
    let mut caps = ExtendedCaps::default();
    let mut offset = (((hccparams1 >> 16) & 0xFFFF) as u64) * 4;
    caps.xecp_offset = offset as u32;

    let mut guard = 0;
    while offset != 0 && guard < 32 {
        let capability = rd32(mmio + offset);
        let id = capability & 0xFF;
        let next = (((capability >> 8) & 0xFF) as u64) * 4;

        match id {
            // USB Legacy Support: биты 16 / 24 — BIOS/OS owned.
            1 => {
                caps.legacy_support = true;
                caps.bios_owned = capability & (1 << 16) != 0;
                caps.os_owned = capability & (1 << 24) != 0;
            }
            // Supported Protocol: номера портов и скорость протокола.
            2 => {
                // Раскладка Supported Protocol (проверена по QEMU):
                //   dw0: CAP_ID[7:0], NEXT[15:8], ревизия[31:16]
                //        (major — биты 24-31, minor — 16-23)
                //   dw1: имя четырьмя ASCII-байтами ("USB ")
                //   dw2: первый порт[7:0], число портов[15:8]
                let name = rd32(mmio + offset + 4);
                let ports = rd32(mmio + offset + 8);
                let mut text = String::new();
                for shift in [0u32, 8, 16, 24] {
                    let byte = ((name >> shift) & 0xFF) as u8;
                    if byte.is_ascii_graphic() || byte == b' ' {
                        text.push(byte as char);
                    }
                }
                caps.protocols.push((
                    ((capability >> 24) & 0xFF) as u8,
                    ((capability >> 16) & 0xFF) as u8,
                    ((ports >> 0) & 0xFF) as u8,
                    ((ports >> 8) & 0xFF) as u8,
                    text,
                ));
            }
            _ => {}
        }

        if next == 0 {
            break;
        }
        offset += next;
        guard += 1;
    }

    caps
}

/// BIOS → OS handoff для USB Legacy Support (extended capability ID 1).
unsafe fn bios_handoff(mmio: u64, hccparams1: u32) {
    let mut offset = (((hccparams1 >> 16) & 0xFFFF) as u64) * 4;
    let mut guard = 0;

    while offset != 0 && guard < 32 {
        let capability = rd32(mmio + offset);
        let id = capability & 0xFF;
        let next = (((capability >> 8) & 0xFF) as u64) * 4;

        if id == 1 {
            let legsup = mmio + offset;
            let mut value = rd32(legsup);
            if value & (1 << 16) != 0 {
                // BIOS владеет контроллером — забираем ownership.
                value |= 1 << 24;
                wr32(legsup, value);
                let mut deadline = deadline_ms(LEGACY_HANDOFF_TIMEOUT_MS);
                while rd32(legsup) & (1 << 16) != 0 {
                    if deadline.expired() {
                        break;
                    }
                    core::hint::spin_loop();
                }
                value = rd32(legsup);
                // Отключаем SMI, иначе прошивка продолжит вмешиваться.
                wr32(legsup + 4, 0);
            }
            println!(
                "[xHCI] legacy handoff: bios_owned={} os_owned={}",
                (value >> 16) & 1,
                (value >> 24) & 1
            );
            return;
        }

        if next == 0 {
            break;
        }
        offset += next;
        guard += 1;
    }
}

/// Snapshot only after requesting firmware ownership transfer.
unsafe fn handoff_caps(mmio: u64, hccparams1: u32) -> ExtendedCaps {
    bios_handoff(mmio, hccparams1);
    parse_extended_caps(mmio, hccparams1)
}

/// Регистры маршрутизации портов Intel в PCI-конфигурации xHCI.
///
/// На чипсетах Intel USB2-порт физически может быть отдан либо EHCI, либо
/// xHCI. По умолчанию прошивка отдаёт их EHCI (исторически «главному»
/// контроллеру USB2), поэтому xHCI видит свои порты пустыми: `CCS=0` при
/// `PP=1` и `PLS=5 (RxDetect)`.
///
/// Linux делает это в `usb_enable_intel_xhci_ports()` и благодаря этому
/// видит на T450 флешку, камеру и Bluetooth именно на xHCI.
const USB_INTEL_XUSB2PR: u8 = 0xD0;
const USB_INTEL_USB2PRM: u8 = 0xD4;
const USB_INTEL_USB3_PSSEN: u8 = 0xD8;
const USB_INTEL_USB3PRM: u8 = 0xDC;

/// Отдать все переключаемые USB2/USB3-порты контроллеру xHCI.
///
/// Возвращает `(было, стало)` по регистру USB2PR для лога.
pub fn enable_intel_port_routing(bus: u8, dev: u8, func: u8) -> Option<(u32, u32, u32, u32)> {
    unsafe {
        let before2 = crate::drivers::pci::pci_read_u32_config(
            bus, dev, func, USB_INTEL_XUSB2PR,
        );
        let mask2 = crate::drivers::pci::pci_read_u32_config(bus, dev, func, USB_INTEL_USB2PRM);
        let before3 = crate::drivers::pci::pci_read_u32_config(
            bus, dev, func, USB_INTEL_USB3_PSSEN,
        );
        let mask3 = crate::drivers::pci::pci_read_u32_config(bus, dev, func, USB_INTEL_USB3PRM);

        // Маска 0 у обоих регистров означает, что маршрутизации здесь нет
        // (не Intel PCH или порты не переключаются). Тогда не пишем ничего:
        // 0xD0..0xDC у чужих контроллеров заняты под другое.
        if (mask2 == 0 && mask3 == 0)
            || [before2, mask2, before3, mask3].contains(&u32::MAX)
        {
            return None;
        }

        // Enable SuperSpeed terminations before switching the USB2 wires.
        // Otherwise a USB3 device may initially connect at USB2 speed.
        // USB2PRM/USB3PRM identify the switchable ports. Fixed 16/4-port
        // constants both write unadvertised bits and miss larger port sets.
        crate::drivers::pci::pci_write_u32_config(bus, dev, func, USB_INTEL_USB3_PSSEN, mask3);
        crate::drivers::pci::pci_write_u32_config(bus, dev, func, USB_INTEL_XUSB2PR, mask2);

        let after2 = crate::drivers::pci::pci_read_u32_config(
            bus, dev, func, USB_INTEL_XUSB2PR,
        );
        let after3 = crate::drivers::pci::pci_read_u32_config(
            bus, dev, func, USB_INTEL_USB3_PSSEN,
        );
        Some((before2, after2, before3, after3))
    }
}

/// Полная инициализация контроллера и перечисление портов.
pub fn init_controller(bar_phys: u64, mmio_virt: u64) -> bool {
    unsafe {
        let cap0 = rd32(mmio_virt);
        let cap_len = (cap0 & 0xFF) as u64;
        let hci_version = (cap0 >> 16) as u16;

        if (hci_version >> 8) != 1 {
            println!(
                "[xHCI] {:#x}: interface version {}.{} is not xHCI 1.x",
                bar_phys,
                hci_version >> 8,
                hci_version & 0xFF
            );
            return false;
        }

        let hcsparams1 = rd32(mmio_virt + 0x04);
        let hcsparams2 = rd32(mmio_virt + 0x08);
        let hccparams1 = rd32(mmio_virt + 0x10);
        let ac64 = hccparams1 & 1 != 0;
        let ppc = hccparams1 & (1 << 3) != 0;
        let dboff = rd32(mmio_virt + 0x14) as u64;
        let rtsoff = rd32(mmio_virt + 0x18) as u64;

        let max_slots = (hcsparams1 & 0xFF) as u8;
        let max_ports = ((hcsparams1 >> 24) & 0xFF) as u8;
        if max_slots == 0 || max_ports == 0 {
            println!("[xHCI] {:#x}: invalid topology (slots={}, ports={})", bar_phys, max_slots, max_ports);
            return false;
        }

        let op = mmio_virt + cap_len;
        let rt = mmio_virt + rtsoff;
        let db = mmio_virt + dboff;

        println!(
            "[xHCI] {:#x}: v{}.{} slots={} ports={} DBOFF={:#x} RTSOFF={:#x} PPC={}",
            bar_phys,
            hci_version >> 8,
            hci_version & 0xFF,
            max_slots,
            max_ports,
            dboff,
            rtsoff,
            ppc as u8
        );

        let extended = parse_extended_caps(mmio_virt, hccparams1);
        if extended.xecp_offset != 0 {
            println!(
                "[xHCI] xECP at {:#x}: {} protocol(s), legacy support {}",
                extended.xecp_offset,
                extended.protocols.len(),
                if extended.legacy_support { "yes" } else { "no" }
            );
            for (major, minor, from, count, name) in &extended.protocols {
                println!(
                    "[xHCI]   protocol {}: rev {}.{}, ports {}-{}",
                    name,
                    major,
                    minor,
                    from,
                    from.saturating_add(count.saturating_sub(1))
                );
            }
        } else {
            println!("[xHCI] no xECP (no supported protocol info)");
        }

        // Store the state after the ownership request. A pre-handoff snapshot
        // would keep reporting bios_owned even after firmware released it.
        let extended = handoff_caps(mmio_virt, hccparams1);

        // 1. Останавливаем контроллер, если он запущен.
        if rd32(op + USBSTS) & USBSTS_HCH == 0 {
            wr32(op + USBCMD, rd32(op + USBCMD) & !USBCMD_RS);
            let mut deadline = deadline_ms(CONTROLLER_TIMEOUT_MS);
            while rd32(op + USBSTS) & USBSTS_HCH == 0 {
                if deadline.expired() {
                    println!("[xHCI] {:#x}: stop timeout", bar_phys);
                    return false;
                }
                core::hint::spin_loop();
            }
        }

        // 2. Reset
        wr32(op + USBCMD, rd32(op + USBCMD) | USBCMD_HCRST);
        let mut deadline = deadline_ms(CONTROLLER_TIMEOUT_MS);
        while rd32(op + USBCMD) & USBCMD_HCRST != 0 {
            if deadline.expired() {
                println!("[xHCI] {:#x}: reset timeout (HCRST stuck)", bar_phys);
                return false;
            }
            core::hint::spin_loop();
        }
        let mut deadline = deadline_ms(CONTROLLER_TIMEOUT_MS);
        while rd32(op + USBSTS) & USBSTS_CNR != 0 {
            if deadline.expired() {
                println!("[xHCI] {:#x}: controller not ready after reset", bar_phys);
                return false;
            }
            core::hint::spin_loop();
        }

        // 3. DCBAA + scratchpad buffers (нужны для Address Device на реальном
        //    железе, QEMU обычно обходится без них).
        let Some(dcbaa) = OwnedDma::allocate(ac64, 4096) else {
            println!("[xHCI] {:#x}: no memory for DCBAA", bar_phys);
            return false;
        };
        let (dcbaa_phys, dcbaa_virt) = (dcbaa.phys(), dcbaa.virt());
        let mut controller_dma = alloc::vec![dcbaa];

        let scratchpad_count =
            (((hcsparams2 >> 27) & 0x1F) | (((hcsparams2 >> 21) & 0x1F) << 5)) as usize;
        if scratchpad_count > 0 {
            let Some(array) = OwnedDma::allocate(ac64, scratchpad_count * 8) else { return false };
            for index in 0..scratchpad_count {
                let Some(page) = OwnedDma::allocate(ac64, 4096) else {
                    println!("[xHCI] scratchpad allocation failed at {}/{}", index, scratchpad_count);
                    return false;
                };
                wr64(array.virt() + index as u64 * 8, page.phys());
                controller_dma.push(page);
            }
            wr64(dcbaa_virt, array.phys());
            controller_dma.push(array);
        }

        // 4. Command ring
        let Some(mut cmd) = Ring::new(ac64) else { return false };
        cmd.init_link();

        // 5. Event ring + ERST
        let Some(ev) = Ring::new(ac64) else { return false };
        let Some(erst) = OwnedDma::allocate(ac64, 4096) else { return false };
        let (erst_phys, erst_virt) = (erst.phys(), erst.virt());
        controller_dma.push(erst);
        wr64(op + DCBAAP, dcbaa_phys);
        wr64(op + CRCR, cmd.phys | 1);
        wr64(erst_virt, ev.phys);
        wr32(erst_virt + 8, RING_TRBS as u32);
        wr32(erst_virt + 12, 0);
        wr32(rt + IR0_ERSTSZ, 1);
        wr64(rt + IR0_ERSTBA, erst_phys);
        wr64(rt + IR0_ERDP, ev.phys);

        // 6. CONFIG + Run
        wr32(op + CONFIG, max_slots as u32);
        wr32(op + USBSTS, rd32(op + USBSTS)); // clear pending status bits
        wr32(op + USBCMD, rd32(op + USBCMD) | USBCMD_RS);
        let mut deadline = deadline_ms(CONTROLLER_TIMEOUT_MS);
        let mut running = false;
        loop {
            if rd32(op + USBSTS) & USBSTS_HCH == 0 {
                running = true;
                break;
            }
            if deadline.expired() {
                break;
            }
            core::hint::spin_loop();
        }
        if !running {
            println!("[xHCI] {:#x}: controller did not start", bar_phys);
            // Run was issued. HCH may change after the timeout.
            core::mem::forget((cmd, ev, controller_dma));
            return false;
        }

        // Питание портов после запуска.
        //
        // HCCPARAMS1.PPC=1 значит, что питанием управляет ПО, и после
        // HCRESET оно выключено. Без PORT_POWER порты остаются обесточены,
        // а CCS читается как 0 — ровно это было на T450: все 15 портов
        // «пусты», хотя Linux видит на них камеру, Bluetooth и флешку.
        if ppc {
            let mut powered = 0usize;
            for port in 1..=max_ports {
                let reg = op + 0x400 + (port as u64 - 1) * 0x10;
                let portsc = rd32(reg);
                if portsc & PORTSC_PP != 0 {
                    powered += 1;
                    continue;
                }
                wr32(reg, (portsc & !PORTSC_RW1C) | PORTSC_PP);
                sleep_or_spin(20);
                if rd32(reg) & PORTSC_PP != 0 {
                    powered += 1;
                }
            }
            println!("[xHCI] port power: {}/{} on", powered, max_ports);
            if powered < max_ports as usize {
                println!(
                    "[xHCI] warning: {} port(s) still unpowered after PORT_POWER",
                    max_ports as usize - powered
                );
            }
            sleep_or_spin(100);
        }

        let controller = Controller {
            ac64,
            op,
            rt,
            db,
            max_ports,
            dcbaa_virt,
            _controller_dma: controller_dma,
            context_stride: if hccparams1 & (1 << 2) != 0 { 64 } else { 32 },
            cmd,
            ev,
            keys: Vec::new(),
            storage: Vec::new(),
            slots: Vec::new(),
            devices: Vec::new(),
            scratchpad_pages: scratchpad_count,
            connection_changed: [false; 256],
            command_fault: None,
            command_dma: Vec::new(),
            command_rings: Vec::new(),
            port_fail: [0; 256],
            extended,
            enumerated: false,
        };

        // Перечисление портов отложено до `enumerate_now()` (после timer::init):
        // на реальном железе оно занимает секунды и не должно задерживать boot.
        println!(
            "[xHCI] {:#x}: running, enumeration deferred (scratchpad {} page(s))",
            bar_phys, controller.scratchpad_pages
        );
        XHCI.take().expect("exclusive USB init").push(controller);
        true
    }
}

/// Перечисляет подключённые порты и настраивает найденные устройства.
unsafe fn enumerate_ports(ctrl: &mut Controller, controller_index: usize) {
    // После сброса контроллера порты USB3 не сразу показывают подключение:
    // приёмник должен завершить detection, на реальном железе это десятки-сотни
    // миллисекунд. В QEMU готово мгновенно, поэтому раньше дефект не
    // проявлялся: на ноутбуке все 15 портов читались как «empty».
    let mut deadline = deadline_ms(1000);
    // Независимый предел для цикла с задержкой: одна попытка каждые 10 мс.
    for attempt in 0..=100 {
        let connected = (1..=ctrl.max_ports)
            .filter(|port| rd32(ctrl.port_reg(*port)) & PORTSC_CCS != 0)
            .count();
        if connected > 0 || attempt == 100 || deadline.expired() {
            if connected == 0 {
                println!(
                    "[xHCI] no port reports a device after bounded scan (max_ports={})",
                    ctrl.max_ports
                );
            }
            break;
        }
        crate::timer::sleep_ms(10);
    }

    for port in 1..=ctrl.max_ports {
        if ctrl.command_fault.is_some() { break; }
        let portsc = rd32(ctrl.port_reg(port));
        if portsc & PORTSC_CCS == 0 {
            continue;
        }
        // Уже перечисленный порт повторно не сбрасываем: reset отключил бы
        // работающее устройство (клавиатуру или накопитель).
        if ctrl.devices.iter().any(|d| d.port == port) {
            continue;
        }
        ctrl.port_clear_changes(port);
        match ctrl.reset_port(port) {
            Some(speed) => {
                println!(
                    "[xHCI] port {}: connected (speed {} = {})",
                    port,
                    speed,
                    speed_name(speed)
                );
                enumerate_device(ctrl, controller_index, port, speed);
                if !ctrl.devices.iter().any(|d| d.port == port) {
                    ctrl.port_fail[port as usize] = 1;
                }
            }
            None => {
                ctrl.port_fail[port as usize] = 1;
                println!("[xHCI] port {}: reset failed", port);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::dma::DROPS;

    fn controller(mmio: &mut [u32; 512]) -> Controller {
        let base = mmio.as_mut_ptr() as u64;
        Controller {
            ac64: true,
            op: base, rt: base + 0x100, db: base + 0x200, max_ports: 1,
            dcbaa_virt: base + 0x300, _controller_dma: Vec::new(), context_stride: 32,
            cmd: Ring::new(true).unwrap(), ev: Ring::new(true).unwrap(),
            keys: Vec::new(), storage: Vec::new(), slots: Vec::new(), devices: Vec::new(),
            scratchpad_pages: 0, extended: ExtendedCaps::default(), enumerated: false,
            connection_changed: [false; 256], command_fault: None,
            command_dma: Vec::new(), command_rings: Vec::new(), port_fail: [0; 256],
        }
    }

    unsafe fn completion(ctrl: &Controller, index: usize, ptr: u64, slot: u8, code: u32) {
        ctrl.ev.write_trb(index, ptr, code << 24, command_control(TRB_COMMAND_COMPLETION, slot, 0) | 1);
    }

    #[test]
    fn legacy_diagnostics_use_post_handoff_ownership() {
        let mut mmio = [0u32; 64];
        let base = mmio.as_mut_ptr() as u64;
        let hcc = 0x10 << 16; // extended capability at byte 0x40
        mmio[0x40 / 4] = 1 | (1 << 16);
        mmio[0x44 / 4] = u32::MAX;
        assert!(unsafe { parse_extended_caps(base, hcc) }.bios_owned);
        crate::timer::with_ticking_clock(4, move || unsafe {
            wr32(base + 0x40, rd32(base + 0x40) & !(1 << 16));
        }, || {
            let caps = unsafe { handoff_caps(base, hcc) };
            assert!(caps.legacy_support);
            assert!(!caps.bios_owned);
            assert!(caps.os_owned);
        });
        assert_eq!(mmio[0x44 / 4], 0);
    }

    #[test]
    fn dma_policy_checks_translated_physical_pages_not_virtual_pointer() {
        use crate::memory::dma::PHYSICAL_OVERRIDE;
        let top = 1usize << 32;
        PHYSICAL_OVERRIDE.set(Some(top - 4096));
        let ring = Ring::new(false).unwrap();
        assert_eq!(ring.phys, (top - 4096) as u64);
        assert_ne!(ring.phys, ring.virt);
        // Requested bytes fit, but the complete (page-rounded) allocation doesn't.
        PHYSICAL_OVERRIDE.set(Some(top - 64));
        assert!(OwnedDma::allocate(false, 64).is_none());
        PHYSICAL_OVERRIDE.set(Some(top));
        assert!(Ring::new(false).is_none());
        let mut ring = Ring::new(true).unwrap();
        unsafe {
            ring.init_link();
            assert_eq!(rd32(ring.virt + ((RING_TRBS - 1) * TRB_SIZE + 4) as u64), 1);
        }
        PHYSICAL_OVERRIDE.set(None);
        assert!(!dma_range_supported(true, u64::MAX, 2));
        assert!(!dma_range_supported(true, 0, 0));
    }

    #[test]
    fn control_short_counts_residual_but_requires_matching_status() {
        for status in [false, true] {
            let mut mmio = [0; 512];
            let mut ctrl = controller(&mut mmio);
            let mut ring = Ring::new(true).unwrap();
            // Setup at last usable slot, data/status after wrap.
            ring.index = RING_TRBS - 2;
            unsafe {
                ring.init_link();
                let flags = command_control(TRB_TRANSFER_EVENT, 1, 1) | 1;
                ctrl.ev.write_trb(0, ring.phys + 32, CC_SUCCESS << 24, flags);
                ctrl.ev.write_trb(1, ring.phys + 16, CC_SUCCESS << 24, flags | (1 << 2));
                ctrl.ev.write_trb(2, ring.phys, (CC_SHORT_PACKET << 24) | 5, flags);
                if status { ctrl.ev.write_trb(3, ring.phys + 16, CC_SUCCESS << 24, flags); }
                assert_eq!(control_transfer_raw(&mut ctrl, 1, &mut ring, 0x80, 6, 0x100, 0,
                    Some((8, 0x1_0000_0000))), if status { Ok(3) } else { Err(UsbError::Timeout) });
                assert_eq!(rd32(ring.virt + 4), 1); // high data address not truncated
            }
        }
    }

    #[test]
    fn budget_keeps_first_unhandled_event_even_on_ring_wrap() {
        for count in [64, 65, 128, 130] {
            let mut mmio = [0; 512];
            let mut ctrl = controller(&mut mmio);
            ctrl.ev.index = 230;
            for n in 230..230 + count {
                let cycle = u32::from(n < RING_TRBS);
                unsafe { ctrl.ev.write_trb(n % RING_TRBS, (n as u64) << 4, 0, cycle) };
            }
            // Entries following the wrapped producer still have the old cycle.
            unsafe { ctrl.ev.write_trb((230 + count) % RING_TRBS, 0, 0, 1) };
            for consumed in (64..count + 64).step_by(64) {
                unsafe { ctrl.drain_events() };
                assert_eq!(ctrl.ev.index, (230 + consumed.min(count)) % RING_TRBS);
            }
            assert!(unsafe { ctrl.next_event() }.is_none());
        }
    }

    #[test]
    fn recovery_words_and_command_wait_dispatch() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        let output = OwnedDma(DmaBuffer::allocate(4096).unwrap());
        let ring = Ring::new(true).unwrap();
        ctrl.slots.push(SlotState {
            slot: 1, port: 1, speed: SPEED_HIGH, ep0: None, context: Some(output),
            pending_dma: None, failed: false,
        });
        ctrl.slots.push(SlotState {
            slot: 2, port: 2, speed: SPEED_FULL, ep0: None, context: None,
            pending_dma: None, failed: false,
        });
        ctrl.keys.push(HidKeyboard {
            slot: 2, dci: 3, ring: Ring::new(true).unwrap(),
            report: OwnedDma(DmaBuffer::allocate(64).unwrap()),
            max_packet: 8, pending: true, reports: 0,
        });
        unsafe {
            wr32(ctrl.port_reg(1), PORTSC_CSC | PORTSC_CCS);
            wr32(ctrl.port_reg(2), PORTSC_CCS);
            wr32(ctrl.slots[0].context.as_ref().unwrap().virt() + 3 * 32, 2);
            ctrl.ev.write_trb(0, 0, CC_SUCCESS << 24, command_control(TRB_TRANSFER_EVENT, 2, 3) | 1);
            ctrl.ev.write_trb(1, 1 << 24, 0, (TRB_PORT_STATUS_CHANGE << 10) | 1);
            completion(&ctrl, 2, ctrl.cmd.phys + 32, 1, 5); // stale completion for same slot
            completion(&ctrl, 3, ctrl.cmd.phys, 1, CC_SUCCESS);
            completion(&ctrl, 4, ctrl.cmd.phys + 16, 1, CC_SUCCESS);
            assert!(ctrl.recover_endpoint(1, 3, &ring));
            assert_eq!(rd32(ctrl.cmd.virt + 8), 0);
            assert_eq!(rd32(ctrl.cmd.virt + 12), 0x0103_3801);
            assert_eq!(rd32(ctrl.cmd.virt + 24), 0);
            assert_eq!(rd32(ctrl.cmd.virt + 28), 0x0103_4001);
            assert_eq!(rd32(ctrl.cmd.virt + 16), ring.phys as u32 | 1);
        }
        assert_eq!(ctrl.keys[0].reports, 1);
        assert!(ctrl.connection_changed[1]);
        assert_eq!(ctrl.ev.index, 5);
    }

    #[test]
    fn initial_port_change_does_not_invalidate_new_slot_but_later_change_does() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            let port_event = Event { param: 1 << 24, status: 0, control: TRB_PORT_STATUS_CHANGE << 10 };
            wr32(ctrl.port_reg(1), PORTSC_CCS | PORTSC_CSC);
            ctrl.dispatch_event(port_event);
            // The model uses plain MMIO memory. Apply the hardware's W1C
            // behavior after dispatch acknowledged PORTSC.CSC.
            wr32(ctrl.port_reg(1), PORTSC_CCS);
            assert!(!ctrl.port_connection_valid(1));
            ctrl.port_clear_changes(1);
            assert!(ctrl.port_connection_valid(1));

            wr32(ctrl.port_reg(1), PORTSC_CCS | PORTSC_CSC);
            ctrl.dispatch_event(port_event);
            wr32(ctrl.port_reg(1), PORTSC_CCS);
            assert!(!ctrl.port_connection_valid(1));
        }
    }

    #[test]
    fn reset_waits_for_recovery_even_if_port_already_reports_enabled() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            let reg = ctrl.port_reg(1);
            let ready = PORTSC_CCS | PORTSC_PED | PORTSC_PP | (SPEED_HIGH << PORTSC_SPEED_SHIFT);
            wr32(reg, ready);
            // Mock port retains the written PR until the hook clears it.
            crate::timer::with_ticking_clock(1, move || wr32(reg, ready), || {
                assert_eq!(ctrl.reset_port(1), Some(SPEED_HIGH));
                assert_eq!(crate::timer::now_ns(), (1 + PORT_RESET_RECOVERY_MS) * 1_000_000);
            });
        }
    }

    #[test]
    fn address_device_is_not_submitted_after_port_is_replaced_during_enable_slot() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            let port = ctrl.port_reg(1);
            let events = ctrl.ev.virt;
            wr32(port, PORTSC_CCS);
            completion(&ctrl, 1, ctrl.cmd.phys, 1, CC_SUCCESS);
            completion(&ctrl, 2, ctrl.cmd.phys + 16, 1, CC_SUCCESS);
            crate::timer::with_ticking_clock(1, move || {
                wr32(port, PORTSC_CCS | PORTSC_CSC);
                wr64(events, 1 << 24);
                wr32(events + 12, (TRB_PORT_STATUS_CHANGE << 10) | 1);
            }, || enumerate_device(&mut ctrl, 0, 1, SPEED_SUPER));
            assert_eq!(rd32(ctrl.cmd.virt + 28) >> 10 & 0x3f, TRB_DISABLE_SLOT);
            assert_eq!(ctrl.cmd.index, 2);
            assert!(ctrl.slots.is_empty());
            assert!(ctrl.connection_changed[1]);
        }
    }

    #[test]
    fn ep0_does_not_ring_doorbell_for_a_replaced_port() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        ctrl.slots.push(SlotState {
            slot: 1, port: 1, speed: SPEED_SUPER, ep0: Some(Ring::new(true).unwrap()),
            context: None, pending_dma: None, failed: false,
        });
        unsafe {
            wr32(ctrl.port_reg(1), PORTSC_CCS | PORTSC_CSC);
            assert_eq!(slot_control(&mut ctrl, 1, 0, 9, 1, 0, None), Err(UsbError::NoDevice));
            assert_eq!(rd32(ctrl.db + 4), 0);
            assert_eq!(ctrl.slots[0].ep0.as_ref().unwrap().index, 0);
        }
    }

    #[test]
    fn replacement_during_set_address_recovery_does_not_get_ep0_requests() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            let port = ctrl.port_reg(1);
            wr32(port, PORTSC_CCS | PORTSC_PED);
            completion(&ctrl, 0, ctrl.cmd.phys, 1, CC_SUCCESS);
            completion(&ctrl, 1, ctrl.cmd.phys + 16, 1, CC_SUCCESS);
            let disable_event = ctrl.ev.virt + 32;
            let disable_trb = ctrl.cmd.phys + 32;
            let doorbell = ctrl.db + 4;
            // Enable Slot and Address Device complete at ticks 1 and 2.
            // At tick 3 the device is already replaced, even though CCS
            // and PED still read as set. EP0 must not have been rung yet.
            crate::timer::with_ticking_clock(3, move || {
                assert_eq!(rd32(doorbell), 0);
                wr32(port, PORTSC_CCS | PORTSC_PED | PORTSC_CSC);
                // Cleanup completion must only become visible after the
                // settle wait stops processing events for this connection.
                wr64(disable_event, disable_trb);
                wr32(disable_event + 8, CC_SUCCESS << 24);
                wr32(disable_event + 12, command_control(TRB_COMMAND_COMPLETION, 1, 0) | 1);
            }, || enumerate_device(&mut ctrl, 0, 1, SPEED_SUPER));
            assert_eq!(rd32(doorbell), 0);
            assert_eq!(ctrl.cmd.index, 3);
            assert!(ctrl.slots.is_empty());
        }
    }

    #[test]
    fn address_timeout_keeps_first_fault_and_dma_even_with_late_completion() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            let portsc = PORTSC_CCS | PORTSC_PED | PORTSC_PP | (SPEED_SUPER << PORTSC_SPEED_SHIFT);
            wr32(ctrl.port_reg(1), portsc);
            wr32(ctrl.op + USBSTS, 1 << 12);
            wr32(ctrl.op + CRCR, 1 << 3);
            completion(&ctrl, 0, ctrl.cmd.phys, 1, CC_SUCCESS);
            let before = DROPS.get();
            enumerate_device(&mut ctrl, 0, 1, SPEED_SUPER);
            let fault = ctrl.command_fault.unwrap();
            assert_eq!(fault.reason, CommandFailure::Timeout);
            assert_eq!((fault.trb_type, fault.slot, fault.dci), (TRB_ADDRESS_DEVICE, 1, 0));
            assert_eq!(fault.portsc, Some((1, portsc)));
            assert_eq!(fault.usbsts, 1 << 12);
            assert_eq!(fault.crcr_lo, 1 << 3);
            assert_eq!(fault.erdp, ctrl.ev.phys + 16);
            assert_eq!(ctrl.cmd.index, 2); // no Disable Slot on quarantined ring

            completion(&ctrl, 1, fault.trb_phys + 16, 1, 5);
            completion(&ctrl, 2, fault.trb_phys, 1, CC_SUCCESS);
            ctrl.drain_events();
            assert_eq!(ctrl.command_fault.unwrap().late_completion, Some((CC_SUCCESS, 0)));
            assert!(ctrl.slots[0].context.is_some());
            assert!(ctrl.slots[0].ep0.is_some());
            assert_eq!(ctrl.command_dma.len(), 1);
            assert_eq!(DROPS.get(), before);
        }
    }

    #[test]
    fn address_device_accepts_slow_completion_but_keeps_a_finite_deadline() {
        for (command, completion_ms, expected) in [
            (TRB_ADDRESS_DEVICE, 250, Some(CC_SUCCESS)),
            (TRB_ADDRESS_DEVICE, ADDRESS_DEVICE_TIMEOUT_MS, None),
            (TRB_DISABLE_SLOT, 250, None),
        ] {
            let mut mmio = [0; 512];
            let mut ctrl = controller(&mut mmio);
            let event = ctrl.ev.virt;
            let submitted = ctrl.cmd.phys;
            crate::timer::with_ticking_clock(completion_ms, move || unsafe {
                wr64(event, submitted);
                wr32(event + 8, CC_SUCCESS << 24);
                wr32(event + 12, command_control(TRB_COMMAND_COMPLETION, 1, 0) | 1);
            }, || unsafe {
                let cc = ctrl.command(0, command, 1).map(|event| event.completion_code());
                assert_eq!(cc, expected);
                match ctrl.command_fault {
                    None => assert_eq!(ctrl.ev.index, 1),
                    Some(fault) => {
                        assert_eq!(fault.reason, CommandFailure::Timeout);
                        let timeout = if command == TRB_ADDRESS_DEVICE { ADDRESS_DEVICE_TIMEOUT_MS }
                            else { COMMAND_TIMEOUT_MS };
                        assert_eq!(fault.observed_ms, timeout);
                        assert_eq!(ctrl.ev.index, 0); // Do not pop at or beyond the deadline.
                        if completion_ms == timeout {
                            ctrl.drain_events();
                            assert_eq!(ctrl.command_fault.unwrap().late_completion, Some((CC_SUCCESS, timeout)));
                            assert!(ctrl.command(0, TRB_ENABLE_SLOT, 0).is_none());
                        }
                    }
                }
            });
        }
    }

    #[test]
    fn quarantine_on_last_port_removes_visible_devices_in_same_poll() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        ctrl.max_ports = 2;
        let device = |slot, port| UsbDeviceInfo {
            controller: 0, slot, port, speed: SPEED_HIGH, vendor: 1, product: 2,
            class: 8, subclass: 6, protocol: 0x50, kind: "storage",
        };
        for port in 1..=2 {
            ctrl.devices.push(device(port, port));
            ctrl.slots.push(SlotState {
                slot: port, port, speed: SPEED_HIGH, ep0: Some(Ring::new(true).unwrap()),
                context: None, pending_dma: None, failed: false,
            });
        }
        // First port remains physically connected. Disconnect the last
        // port, but don't acknowledge Disable Slot on the command ring.
        unsafe { wr32(ctrl.port_reg(1), PORTSC_CCS | PORTSC_PED) };
        XHCI.take().unwrap().push(ctrl);
        let before = DROPS.get();
        let first_poll = poll_hotplug();
        let second_poll = poll_hotplug();
        let ctrl = XHCI.take().unwrap().pop().unwrap();
        assert_eq!(first_poll, (0, 2));
        assert_eq!(second_poll, (0, 0));
        assert!(ctrl.devices.is_empty());
        assert_eq!(ctrl.command_fault.unwrap().trb_type, TRB_DISABLE_SLOT);
        assert_eq!(ctrl.slots.len(), 2);
        assert_eq!(DROPS.get(), before);
    }

    #[test]
    fn late_address_completion_behind_two_poll_budgets_cannot_revive_the_controller() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        unsafe {
            assert!(ctrl.command(0, TRB_ADDRESS_DEVICE, 1).is_none());
            let fault = ctrl.command_fault.unwrap();
            for index in 0..129 {
                completion(&ctrl, index, fault.trb_phys + 16, 1, CC_SUCCESS);
            }
            completion(&ctrl, 129, fault.trb_phys, 1, CC_SUCCESS);
            for expected in [64, 128] {
                ctrl.drain_events();
                assert_eq!(ctrl.ev.index, expected);
                assert!(ctrl.command_fault.unwrap().late_completion.is_none());
            }
            ctrl.drain_events();
            assert_eq!(ctrl.ev.index, 130);
            assert_eq!(ctrl.command_fault.unwrap().late_completion, Some((CC_SUCCESS, 0)));
            assert!(ctrl.command(0, TRB_ENABLE_SLOT, 0).is_none());
            assert_eq!(ctrl.cmd.index, 1);
        }
    }

    #[test]
    fn hid_does_not_requeue_a_report_after_port_replacement() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        ctrl.slots.push(SlotState {
            slot: 1, port: 1, speed: SPEED_FULL, ep0: None, context: None,
            pending_dma: None, failed: false,
        });
        ctrl.keys.push(HidKeyboard {
            slot: 1, dci: 3, ring: Ring::new(true).unwrap(),
            report: OwnedDma(DmaBuffer::allocate(64).unwrap()),
            max_packet: 8, pending: true, reports: 0,
        });
        let before = DROPS.get();
        unsafe {
            wr32(ctrl.port_reg(1), PORTSC_CCS | PORTSC_CSC);
            ctrl.dispatch_event(Event { param: 1 << 24, status: 0, control: TRB_PORT_STATUS_CHANGE << 10 });
            // Hardware clears CSC on acknowledgement, but the old slot is still invalid.
            wr32(ctrl.port_reg(1), PORTSC_CCS);
            ctrl.dispatch_event(Event {
                param: ctrl.keys[0].ring.phys, status: CC_SUCCESS << 24,
                control: command_control(TRB_TRANSFER_EVENT, 1, 3),
            });
            assert_eq!(rd32(ctrl.db + 4), 0);
        }
        assert!(!ctrl.keys[0].pending);
        assert_eq!(ctrl.keys[0].reports, 0);
        assert_eq!(ctrl.keys[0].ring.index, 0);
        assert_eq!(DROPS.get(), before); // Disable Slot still owns reclamation.
    }

    #[test]
    fn dma_survives_unacknowledged_transfer_and_disable_slot() {
        for complete in [true, false] {
            let mut mmio = [0; 512];
            let mut ctrl = controller(&mut mmio);
            let output = OwnedDma(DmaBuffer::allocate(4096).unwrap());
            unsafe { wr32(ctrl.dcbaa_virt + 8, output.phys() as u32) };
            ctrl.slots.push(SlotState {
                slot: 1, port: 1, speed: SPEED_HIGH, ep0: Ring::new(true), context: Some(output),
                pending_dma: None, failed: false,
            });
            let before = DROPS.get();
            let mut dst = [0xaa; 8];
            unsafe {
                wr32(ctrl.port_reg(1), PORTSC_CCS);
                assert_eq!(slot_control(&mut ctrl, 1, 0x80, 6, 0x100, 0, Some(&mut dst)), Err(UsbError::Timeout));
                assert_eq!(dst, [0xaa; 8]);
                assert!(ctrl.slots[0].pending_dma.is_some());
                assert_eq!(DROPS.get(), before);
                if complete {
                    completion(&ctrl, 0, ctrl.cmd.phys, 1, CC_SUCCESS);
                }
                ctrl.disable_slot(1);
                assert_eq!(rd32(ctrl.cmd.virt + 12), 0x0100_2801);
                if complete {
                    assert!(ctrl.slots.is_empty());
                    assert_eq!(rd32(ctrl.dcbaa_virt + 8), 0);
                    assert_eq!(DROPS.get(), before + 3);
                } else {
                    assert!(ctrl.command_fault.is_some());
                    assert_eq!(ctrl.slots.len(), 1);
                    assert_eq!(DROPS.get(), before);
                    assert!(ctrl.command(0, TRB_ENABLE_SLOT, 0).is_none());
                    assert_eq!(ctrl.cmd.index, 1);
                }
            }
        }
    }

    #[test]
    fn slow_cache_status_has_a_separate_bounded_wait() {
        for (wait, at, accepted) in [
            (BulkWait::Normal, 1_100, false),
            (BulkWait::CacheStatus, 1_100, true),
            (BulkWait::CacheStatus, 5_000, false),
        ] {
            let mut mmio = [0; 512];
            let mut ctrl = controller(&mut mmio);
            let event = ctrl.ev.virt;
            crate::timer::with_ticking_clock(at, move || unsafe {
                wr64(event, 0x8100);
                wr32(event + 8, CC_SUCCESS << 24);
                wr32(event + 12, command_control(TRB_TRANSFER_EVENT, 1, 3) | 1);
            }, || unsafe {
                let result = ctrl.wait_transfer_event(1, 3, 0x8100, wait.timeout_ms(BULK_TIMEOUT_MS));
                assert_eq!(result, accepted.then_some((CC_SUCCESS, 0)));
                assert_eq!(ctrl.ev.index, usize::from(accepted));
            });
        }
    }

    #[test]
    fn late_bulk_event_cannot_complete_next_transfer_or_release_its_dma() {
        let mut mmio = [0; 512];
        let mut ctrl = controller(&mut mmio);
        let output = OwnedDma(DmaBuffer::allocate(4096).unwrap());
        let ring = Ring::new(true).unwrap();
        ctrl.keys.push(HidKeyboard {
            slot: 2, dci: 3, ring: Ring::new(true).unwrap(),
            report: OwnedDma(DmaBuffer::allocate(64).unwrap()),
            max_packet: 8, pending: true, reports: 0,
        });
        ctrl.slots.push(SlotState {
            slot: 1, port: 1, speed: SPEED_HIGH, ep0: None, context: Some(output),
            pending_dma: None, failed: false,
        });
        ctrl.slots.push(SlotState {
            slot: 2, port: 2, speed: SPEED_FULL, ep0: None, context: None,
            pending_dma: None, failed: false,
        });
        unsafe {
            wr32(ctrl.port_reg(2), PORTSC_CCS);
            // Running bulk IN; the old completion is for the same slot and DCI.
            wr32(ctrl.slots[0].context.as_ref().unwrap().virt() + 3 * 32, 1);
            ctrl.ev.write_trb(0, ring.phys + 16, CC_SUCCESS << 24,
                command_control(TRB_TRANSFER_EVENT, 1, 3) | 1);
            // An unrelated keyboard report must be serviced even while the
            // storage waiter owns the controller and will eventually time out.
            ctrl.ev.write_trb(1, ctrl.keys[0].ring.phys, CC_SUCCESS << 24,
                command_control(TRB_TRANSFER_EVENT, 2, 3) | 1);
        }
        ctrl.storage.push(StorageDevice {
            connection: 1, slot: 1, port: 1, speed: SPEED_HIGH, max_burst: 0,
            vendor: 0, product: 0, interface: 0, in_address: 0x81, out_address: 2,
            in_ep: BulkEndpoint { dci: 3, max_packet: 512, ring: Some(ring) },
            out_ep: BulkEndpoint { dci: 4, max_packet: 512, ring: None },
            max_transfer: 512,
        });
        let before = DROPS.get();
        let mut dst = [0xaa; 512];
        unsafe {
            assert_eq!(bulk_chunk(&mut ctrl, 0, true, 3, &mut dst, BulkWait::Normal), Err(UsbError::Timeout));
            assert_eq!(rd32(ctrl.cmd.virt + 12), 0x0103_3c01); // Stop Endpoint
        }
        assert_eq!(dst, [0xaa; 512]);
        assert!(ctrl.slots[0].failed);
        assert!(ctrl.slots[0].pending_dma.is_some());
        assert_eq!(DROPS.get(), before);
        assert_eq!(ctrl.keys[0].reports, 1);
        // The Stop Endpoint command also timed out in this model. Further
        // keyboard events cannot queue new DMA on the quarantined controller.
        assert!(ctrl.command_fault.is_some());
        let next = ctrl.keys[0].ring.index;
        unsafe {
            ctrl.dispatch_event(Event {
                param: ctrl.keys[0].ring.phys, status: CC_SUCCESS << 24,
                control: command_control(TRB_TRANSFER_EVENT, 2, 3),
            });
        }
        assert_eq!(ctrl.keys[0].ring.index, next);
        assert_eq!(ctrl.keys[0].reports, 1);
    }
}

