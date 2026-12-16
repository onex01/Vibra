use crate::println;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use super::pic;

// Частота системного таймера (legacy PIT), Гц — используется только для калибровки
pub const TIMER_HZ: u64 = 100;

#[repr(C)]
pub struct InterruptStackFrame {
    pub instruction_pointer: u64,
    pub code_segment: u64,
    pub cpu_flags: u64,
    pub stack_pointer: u64,
    pub stack_segment: u64,
}

#[derive(Clone, Copy)]
#[repr(C, packed)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        IdtEntry {
            offset_low: 0, selector: 0, ist: 0,
            type_attr: 0, offset_mid: 0, offset_high: 0, zero: 0,
        }
    }

    fn set_handler(&mut self, handler: u64) {
        self.set_handler_with_ist(handler, 0);
    }

    // ist: 1-based индекс в TSS.IST (0 = обычный стек)
    fn set_handler_with_ist(&mut self, handler: u64, ist: u16) {
        // Берём ТЕКУЩИЙ селектор кода — IDT строится после gdt::init(),
        // так что это будет наш KERNEL_CS.
        let cs: u16;
        unsafe { asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack, preserves_flags)); }
        self.offset_low = handler as u16;
        self.offset_mid = (handler >> 16) as u16;
        self.offset_high = (handler >> 32) as u32;
        self.selector = cs;
        self.ist = (ist & 0x7) as u8;
        self.type_attr = 0x8E;
        self.zero = 0;
    }
}

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

static mut IDT: [IdtEntry; 256] = [IdtEntry::missing(); 256];

/// Виртуальный адрес IDT — VMM проверяет его маппинг перед сменой CR3.
pub fn base_address() -> u64 {
    unsafe { core::ptr::addr_of!(IDT) as u64 }
}

pub static TICKS: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn outb(port: u16, value: u8) {
    asm!("out dx, al", in("dx") port, in("al") value, options(nostack, preserves_flags));
}

// Программируем PIT (канал 0) на TIMER_HZ
unsafe fn init_pit() {
    let divisor = (1_193_182u64 / TIMER_HZ) as u16;
    outb(0x43, 0x36); // канал 0, lobyte/hibyte, режим 3 (square wave)
    outb(0x40, divisor as u8);
    outb(0x40, (divisor >> 8) as u8);
}

pub fn init() {
    unsafe {
        println!("[IDT] Setting up IDT...");

        // Исключения CPU.
        IDT[0].set_handler(isr_divide_by_zero as *const () as u64);
        IDT[2].set_handler_with_ist(isr_nmi as *const () as u64, crate::gdt::NMI_IST_INDEX);
        IDT[6].set_handler(isr_invalid_opcode as *const () as u64);
        IDT[8].set_handler_with_ist(isr_double_fault as *const () as u64, crate::gdt::DOUBLE_FAULT_IST_INDEX);
        IDT[13].set_handler(isr_general_protection as *const () as u64);
        IDT[14].set_handler(isr_page_fault as *const () as u64);
        IDT[7].set_handler(isr_device_not_available as *const () as u64);
        IDT[3].set_handler(isr_breakpoint as *const () as u64);
        IDT[1].set_handler(isr_debug as *const () as u64);

        // Остальные исключения: раньше их дескрипторы были `missing()`, и
        // любое из них (#OF, #BR, #AC, #MC…) превращалось в #NP → #DF →
        // triple fault без единой строки в логе. Теперь каждое печатает
        // вектор и состояние, а пользовательский процесс убивается.
        install_unexpected_handlers();

        // === Hardware IRQs (PIC primary + APIC ready) ===
        // Vector 32: PIC PIT timer (naked stub для context switch)
        IDT[pic::PIC1_OFFSET as usize + 0].set_handler(
            crate::task::ctx_switch::timer_naked_stub as *const () as u64);
        // Vector 33: PIC keyboard
        IDT[pic::PIC1_OFFSET as usize + 1].set_handler(isr_keyboard as *const () as u64);
        // Vector 36: PIC serial (COM1 IRQ4) — только debug-сборка, см. serial.rs.
        #[cfg(feature = "serial-debug")]
        IDT[pic::PIC1_OFFSET as usize + 4].set_handler(isr_serial as *const () as u64);
        // Spurious
        IDT[pic::PIC1_OFFSET as usize + 7].set_handler(isr_spurious_master as *const () as u64);
        IDT[pic::PIC2_OFFSET as usize + 7].set_handler(isr_spurious_slave as *const () as u64);

        // Vector 44: PS/2 мышь (IRQ12 = PIC2_OFFSET + 4)
        IDT[pic::PIC2_OFFSET as usize + 4].set_handler(isr_mouse as *const () as u64);

        // Vector 0x81: Soft IRQ (yield/exit)
        IDT[0x81].set_handler(crate::task::ctx_switch::softirq_naked_stub as *const () as u64);

        // LAPIC spurious (0xFF)
        IDT[0xFF].set_handler(isr_lapic_spurious as *const () as u64);

        // Vector 48: LAPIC timer fallback (когда PIC IRQ0 не доставляется).
        // Обработчик обязателен всегда: если таймер случайно запущен,
        // прерывание без дескриптора даёт #GP и остановку машины.
        IDT[crate::interrupts::apic::VEC_LAPIC_TIMER as usize]
            .set_handler(isr_timer_apic as *const () as u64);

        let idt_ptr = IdtPointer {
            limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
            base: core::ptr::addr_of!(IDT) as u64,
        };

        asm!("lidt [{}]", in(reg) &idt_ptr, options(readonly, nostack));

        init_pit();
        println!("[IDT] IDT loaded (PIC primary: timer=v32, kbd=v33)");
    }
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

// ============ Hardware IRQ handlers (APIC mode) ============

extern "x86-interrupt" fn isr_keyboard(_frame: InterruptStackFrame) {
    // IRQ1 и IRQ12 делят один буфер i8042; источник байта определяет status.
    // Никакого println! из ISR: spin-локи serial/framebuffer могут быть
    // заняты основным потоком — печать из прерывания вешает машину.
    crate::keyboard::handle_interrupt(1);
    // EOI: PIC или LAPIC — зависит от того, кто управляет IRQ1
    if crate::interrupts::apic::is_active() {
        crate::interrupts::apic::eoi();
    } else {
        unsafe { crate::interrupts::pic::eoi(1); }
    }
}

// Serial port handler (IRQ4 via IO APIC, vector 36).
// Только debug: в release IRQ4 замаскирован, а обработчик не регистрируется.
#[cfg(feature = "serial-debug")]
extern "x86-interrupt" fn isr_serial(_frame: InterruptStackFrame) {
    // Делегируем обработку в модуль serial (он собирает байты в ring buffer)
    crate::serial::handle_interrupt();
}

// PS/2 Mouse handler (IRQ12, vector 44)
extern "x86-interrupt" fn isr_mouse(_frame: InterruptStackFrame) {
    crate::keyboard::handle_interrupt(12);
    // EOI: IRQ12 идёт через PIC2
    if crate::interrupts::apic::is_active() {
        crate::interrupts::apic::eoi();
    } else {
        unsafe { crate::interrupts::pic::eoi(12); }
    }
}

// Spurious: EOI НЕ отправляем
extern "x86-interrupt" fn isr_spurious_master(_frame: InterruptStackFrame) {}
extern "x86-interrupt" fn isr_spurious_slave(_frame: InterruptStackFrame) {}

// LAPIC spurious (vector 0xFF) — не требует EOI, просто iretq
extern "x86-interrupt" fn isr_lapic_spurious(_frame: InterruptStackFrame) {}

/// LAPIC timer (vector 48) — fallback, когда PIC IRQ0 не доставляется.
///
/// Контекст не переключаем: preemption остаётся на PIC-пути, а здесь важно
/// лишь продвигать счётчик тиков и будить спящие задачи. `note_tick`
/// использует try_lock, поэтому вызов безопасен из прерывания.
extern "x86-interrupt" fn isr_timer_apic(_frame: InterruptStackFrame) {
    crate::interrupts::apic::eoi();
    crate::task::note_tick();
}

// ============ Необработанные исключения ============

fn unexpected_name(vector: u8) -> &'static str {
    match vector {
        0 => "#DE divide error",
        1 => "#DB debug",
        3 => "#BP breakpoint",
        4 => "#OF overflow",
        5 => "#BR bound range",
        6 => "#UD invalid opcode",
        7 => "#NM device not available",
        9 => "coprocessor segment overrun",
        10 => "#TS invalid TSS",
        11 => "#NP segment not present",
        12 => "#SS stack fault",
        15 => "reserved",
        16 => "#MF x87 floating point",
        17 => "#AC alignment check",
        18 => "#MC machine check",
        19 => "#XM SIMD floating point",
        20 => "#VE virtualization",
        21 => "#CP control protection",
        22..=28 => "reserved",
        29 => "#VC VMM communication",
        30 => "#SX security",
        31 => "reserved",
        _ => "unknown",
    }
}

/// Общая обработка исключения, для которого нет специального пути.
///
/// Из ring 3 убивает задачу (ядро продолжает работу), из ring 0 — печатает
/// отчёт и останавливается: продолжать после неизвестного исключения нельзя.
fn unexpected_exception(vector: u8, frame: &InterruptStackFrame, error_code: Option<u64>) {
    let is_user = frame.code_segment & 3 == 3;
    println!(
        "\n!!! CPU EXCEPTION {} ({}) error={:?} !!!",
        vector,
        unexpected_name(vector),
        error_code
    );
    dump_frame(frame);
    if is_user {
        println!("[KILL] User process terminated (vector {})", vector);
        crate::task::kill_current_and_yield();
    } else {
        println!("[FATAL] Unhandled kernel exception {} — halting", vector);
        super::halt_loop();
    }
}

macro_rules! exception_no_error {
    ($name:ident, $vector:expr) => {
        extern "x86-interrupt" fn $name(frame: InterruptStackFrame) {
            unexpected_exception($vector, &frame, None);
        }
    };
}

macro_rules! exception_with_error {
    ($name:ident, $vector:expr) => {
        extern "x86-interrupt" fn $name(frame: InterruptStackFrame, error_code: u64) {
            unexpected_exception($vector, &frame, Some(error_code));
        }
    };
}

exception_no_error!(unexpected_1, 1);
exception_no_error!(unexpected_3, 3);
exception_no_error!(unexpected_4, 4);
exception_no_error!(unexpected_5, 5);
exception_no_error!(unexpected_7, 7);
exception_no_error!(unexpected_9, 9);
exception_no_error!(unexpected_15, 15);
exception_no_error!(unexpected_16, 16);
exception_no_error!(unexpected_18, 18);
exception_no_error!(unexpected_19, 19);
exception_no_error!(unexpected_20, 20);
exception_no_error!(unexpected_22, 22);
exception_no_error!(unexpected_23, 23);
exception_no_error!(unexpected_24, 24);
exception_no_error!(unexpected_25, 25);
exception_no_error!(unexpected_26, 26);
exception_no_error!(unexpected_27, 27);
exception_no_error!(unexpected_28, 28);
exception_no_error!(unexpected_31, 31);

exception_with_error!(unexpected_10, 10);
exception_with_error!(unexpected_11, 11);
exception_with_error!(unexpected_12, 12);
exception_with_error!(unexpected_17, 17);
exception_with_error!(unexpected_21, 21);
exception_with_error!(unexpected_29, 29);
exception_with_error!(unexpected_30, 30);

/// Поставить обработчик для вектора без отдельной реализации.
fn unexpected_handler(vector: u8) -> u64 {
    match vector {
        1 => unexpected_1 as *const () as u64,
        3 => unexpected_3 as *const () as u64,
        4 => unexpected_4 as *const () as u64,
        5 => unexpected_5 as *const () as u64,
        7 => unexpected_7 as *const () as u64,
        9 => unexpected_9 as *const () as u64,
        10 => unexpected_10 as *const () as u64,
        11 => unexpected_11 as *const () as u64,
        12 => unexpected_12 as *const () as u64,
        15 => unexpected_15 as *const () as u64,
        16 => unexpected_16 as *const () as u64,
        17 => unexpected_17 as *const () as u64,
        18 => unexpected_18 as *const () as u64,
        19 => unexpected_19 as *const () as u64,
        20 => unexpected_20 as *const () as u64,
        21 => unexpected_21 as *const () as u64,
        22 => unexpected_22 as *const () as u64,
        23 => unexpected_23 as *const () as u64,
        24 => unexpected_24 as *const () as u64,
        25 => unexpected_25 as *const () as u64,
        26 => unexpected_26 as *const () as u64,
        27 => unexpected_27 as *const () as u64,
        28 => unexpected_28 as *const () as u64,
        29 => unexpected_29 as *const () as u64,
        30 => unexpected_30 as *const () as u64,
        _ => unexpected_31 as *const () as u64,
    }
}

/// Заполнить дескрипторы 0..32, у которых нет собственного обработчика.
///
/// Форма обработчика уже учитывает наличие error code (см. `has_error_code`),
/// поэтому здесь достаточно одного `set_handler`.
unsafe fn install_unexpected_handlers() {
    for vector in 0..32u8 {
        // 0/2/3/6/7/8/13/14 уже установлены выше.
        if matches!(vector, 0 | 2 | 3 | 6 | 7 | 8 | 13 | 14) {
            continue;
        }
        IDT[vector as usize].set_handler(unexpected_handler(vector));
    }
}

// ============ Исключения CPU ============

fn dump_frame(frame: &InterruptStackFrame) {
    let rip = frame.instruction_pointer;
    let cs = frame.code_segment;
    let flags = frame.cpu_flags;
    let rsp = frame.stack_pointer;
    println!("  RIP={:#018x} CS={:#x} RFLAGS={:#x} RSP={:#018x}", rip, cs, flags, rsp);
}

extern "x86-interrupt" fn isr_divide_by_zero(frame: InterruptStackFrame) {
    println!("\n!!! DIVIDE BY ZERO !!!");
    dump_frame(&frame);
    super::halt_loop();
}

// NMI: на своём IST-стеке, просто логируем и продолжаем
extern "x86-interrupt" fn isr_nmi(frame: InterruptStackFrame) {
    println!("\n[NMI] Non-maskable interrupt received");
    dump_frame(&frame);
}

/// #BP: `int3`. В отладке это точка останова, в остальных случаях —
/// исключение, которое раньше вело в triple fault.
extern "x86-interrupt" fn isr_breakpoint(frame: InterruptStackFrame) {
    println!("\n[#BP] breakpoint");
    dump_frame(&frame);
}

/// #DB: аппаратная отладка (TSS/DR). Продолжать после неё нельзя.
extern "x86-interrupt" fn isr_debug(frame: InterruptStackFrame) {
    println!("\n!!! #DB DEBUG EXCEPTION !!!");
    dump_frame(&frame);
    super::halt_loop();
}

/// #NM: FPU/MMX/SSE недоступны (CR0.TS/EM). Ядро собрано без SSE, а
/// пользовательские задачи SIMD не используют, поэтому это ошибка.
extern "x86-interrupt" fn isr_device_not_available(frame: InterruptStackFrame) {
    println!("\n!!! #NM DEVICE NOT AVAILABLE (FPU/SSE disabled) !!!");
    dump_frame(&frame);
    super::halt_loop();
}

extern "x86-interrupt" fn isr_invalid_opcode(frame: InterruptStackFrame) {
    println!("\n!!! INVALID OPCODE !!!");
    dump_frame(&frame);
    super::halt_loop();
}

// Исключения 8, 13, 14 кладут на стек код ошибки — сигнатура обязана его принимать!
extern "x86-interrupt" fn isr_double_fault(frame: InterruptStackFrame, error_code: u64) -> ! {
    println!("\n!!! DOUBLE FAULT (error={:#x}) !!!", error_code);
    dump_frame(&frame);
    super::halt_loop();
}

extern "x86-interrupt" fn isr_general_protection(frame: InterruptStackFrame, error_code: u64) {
    let is_user = frame.code_segment & 3 == 3;
    println!("\n!!! GENERAL PROTECTION (error={:#x}) !!!", error_code);
    println!("  RIP={:#018x} CS={:#x} RFLAGS={:#x}", frame.instruction_pointer, frame.code_segment, frame.cpu_flags);

    if is_user {
        println!("[KILL] User process terminated (GPF)");
        crate::task::kill_current_and_yield();
    } else {
        super::halt_loop();
    }
}

extern "x86-interrupt" fn isr_page_fault(frame: InterruptStackFrame, error_code: u64) {
    let cr2: u64;
    unsafe { asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack)); }

    let is_user = error_code & 4 != 0;
    let is_user_addr = cr2 < 0x0000_8000_0000_0000; // нижний half = user space

    println!("\n!!! PAGE FAULT !!!");
    println!("  Address (CR2) = {:#018x}", cr2);
    println!("  Error={:#x}: {} | {} | {}",
        error_code,
        if error_code & 1 != 0 { "protection violation" } else { "not-present page" },
        if error_code & 2 != 0 { "write" } else { "read" },
        if is_user { "user" } else { "kernel" },
    );
    println!("  Reserved-bit violation={} instruction-fetch={}",
        error_code & 8 != 0, error_code & 16 != 0);
    dump_frame(&frame);

    if is_user {
        // User page fault — убиваем процесс, ОС продолжает работу.
        // Возврат к упавшей инструкции недопустим: она упадёт снова.
        println!("[KILL] User process terminated (page fault at {:#x})", cr2);
        crate::task::kill_current_and_yield();
    } else if is_user_addr {
        // Kernel-код обратился к user-адресу и не смог его отобразить.
        // Раньше здесь был `return`, и ядро бесконечно падало на той же
        // инструкции. Это дефект ядра, а не пользователя — останавливаемся.
        println!("[FATAL] Kernel page fault on user address — halting");
        super::halt_loop();
    } else {
        // Kernel page fault на kernel-адресе — критическая ошибка
        println!("[FATAL] Kernel page fault — halting");
        super::halt_loop();
    }
}
