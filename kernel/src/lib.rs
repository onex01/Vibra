#![no_std]
#![feature(abi_x86_interrupt)]
#![feature(alloc_error_handler)]
#![deny(improper_ctypes)]

extern crate alloc;

// === Публичные модули ядра ===
pub mod serial;
pub mod gdt;
pub mod memory;
pub mod keyboard;
pub mod framebuffer;
pub mod fs;
pub mod commands;
pub mod shell;
pub mod kernel;
pub mod version;
pub mod interrupts;
pub mod input;
pub mod devices;
pub mod task;
pub mod users;
pub mod cpu_info;
pub mod drivers;
pub mod syscall;
pub mod script;
pub mod boot_log;
pub mod graphics;
pub mod display;
pub mod timer;
pub mod acpi;
pub mod net;
pub mod random;

// === Limine requests (нужны в lib crate для линкера) ===
use limine::request::{FramebufferRequest, HhdmRequest, MemmapRequest, ExecutableAddressRequest, RsdpRequest, SmbiosRequest};
use spin::Mutex;
use commands::CmdResult;

use core::sync::atomic::{AtomicBool, Ordering};

pub static FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest::new();
pub static HHDM_REQUEST: HhdmRequest = HhdmRequest::new();
pub static MEMORY_MAP_REQUEST: MemmapRequest = MemmapRequest::new();
pub static EXECUTABLE_ADDR_REQUEST: ExecutableAddressRequest = ExecutableAddressRequest::new();
pub static RSDP_REQUEST: RsdpRequest = RsdpRequest::new();
/// SMBIOS entry point (паспорт машины для `diag hw`).
pub static SMBIOS_REQUEST: SmbiosRequest = SmbiosRequest::new();

mod cancel;

/// Проверить, запросил ли пользователь отмену
pub fn is_cancelled() -> bool {
    cancel::is_cancelled()
}

/// Сбросить флаг отмены
pub fn reset_cancel() {
    // Cancellation is scoped to the current foreground command.
}

/// Установить флаг отмены
pub fn request_cancel() {
    cancel::request_cancel();
}

/// Опросить клавиатуру/COM1 и обработать Ctrl+C / Ctrl+Z.
///
/// Возвращает `true`, если пришла отмена. Длинные команды вызывают это в
/// своих циклах (`tree`, `cp`, `rm`, `top`, `vktst`). Раньше `poll_input`
/// просто выбрасывал клавишу, поэтому Ctrl+C/Ctrl+Z не останавливали `tree`;
/// Ctrl+Z вообще не выставлял флаг.
pub fn poll_cancel() -> bool {
    cancel::poll_cancel()
}

/// Совместимость со старым именем.
pub fn poll_input() {
    let _ = poll_cancel();
}

#[inline]
fn halt() { unsafe { core::arch::asm!("hlt", options(nomem, nostack)); } }

/// Отметка хода загрузки на debugcon (порт 0xE9).
///
/// Нужна машинам без COM1: serial-лог там недоступен, а экран не всегда
/// можно снять. В QEMU `-debugcon file:...` даёт независимый канал, по
/// которому тест видит, до какого шага дошло ядро.
#[inline]
pub fn boot_marker(text: &str) {
    crate::serial::debugcon_println(format_args!("[BOOT] {}", text));
}

/// Текущий RSP — VMM проверяет, что стек остаётся отображённым после смены CR3.
#[inline]
fn current_stack_pointer() -> u64 {
    let rsp: u64;
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack)) };
    rsp
}

// Короткий стресс-тест heap на загрузке: полный прогон доступен командой
// `diag heap-test`, чтобы boot не тратил на него время на каждой машине.
fn heap_stress() {
    const BOOT_ITERS: usize = 256;
    let (iters, ok, drift) = memory::heap::stress(BOOT_ITERS);
    if ok {
        println!("[HEAP] stress: {} iters OK", iters);
    } else {
        println!("[HEAP] stress: {} iters FAILED (drift {} bytes)", iters, drift);
    }
}

/// Регионы, которые обязаны остаться отображёнными после переключения CR3.
///
/// Список строится из живых адресов (функция ядра, RSP, GDT/IDT/TSS, HHDM,
/// framebuffer, куча), а не из констант — так он проверяет реальную раскладку
/// конкретной машины. Используется при активации VMM и командой `diag vmm`.
pub fn vmm_region_checks() -> alloc::vec::Vec<(&'static str, u64)> {
    let hhdm_offset = memory::paging::HHDM_OFFSET.load(Ordering::Relaxed);
    let mut regions: alloc::vec::Vec<(&'static str, u64)> = alloc::vec::Vec::new();

    regions.push(("kernel.text", crate::boot as fn() -> ! as u64));
    regions.push(("kernel.bss", core::ptr::addr_of!(cancel::FOREGROUND) as u64));
    regions.push(("kernel.stack", current_stack_pointer()));
    regions.push(("hhdm", hhdm_offset));

    if let Some(fb_resp) = FRAMEBUFFER_REQUEST.response() {
        if let Some(fb) = fb_resp.framebuffers().first() {
            let fb_virt = fb.address() as u64;
            let fb_size = (fb.pitch as u64) * fb.height;
            if fb_virt != 0 && fb_size != 0 {
                regions.push(("framebuffer", fb_virt));
                regions.push(("fb.last", fb_virt + fb_size - 1));
            }
        }
    }

    regions.push(("gdt", gdt::gdt_address()));
    regions.push(("tss", gdt::tss_address()));
    let (df_top, nmi_top) = gdt::ist_stack_tops();
    regions.push(("ist.df", df_top));
    regions.push(("ist.nmi", nmi_top));
    regions.push(("idt", interrupts::idt::base_address()));

    let (heap_start, heap_end) = memory::heap::region();
    if heap_end > heap_start {
        regions.push(("heap.first", heap_start as u64));
        regions.push(("heap.last", (heap_end - 1) as u64));
    }

    regions
}

/// Публичные типы для shell loop (используются vibra)
pub struct BootConsole {
    pub console: framebuffer::Console,
}

/// Точка входа ядра: полная инициализация + shell.
/// Вызывается из _start() бинарника.
pub fn boot() -> ! {
    let bc = init();
    shell_loop(bc);
}

/// Инициализация ядра. Возвращает BootConsole с готовой framebuffer консолью.
/// Вызывается vibra для запуска своего shell loop.
pub fn init() -> BootConsole {
    serial::init();
    framebuffer::init_boot_console();
    println!("[BOOT] Step 1: serial OK");
    println!(
        "[BOOT] COM1: {}",
        if serial::is_present() { "present" } else { "absent — serial output disabled" }
    );
    println!(
        "Vibra {} \"{}\" booting...",
        version::KERNEL_VERSION,
        version::KERNEL_CODENAME
    );

    println!("[BOOT] Step 2: HHDM");
    let hhdm_response = match HHDM_REQUEST.response() {
        Some(r) => r,
        None => { println!("[FATAL] HHDM failed"); loop { halt(); } }
    };
    let hhdm_offset = hhdm_response.offset;
    println!("[BOOT] HHDM offset: {:#x}", hhdm_offset);

    println!("[BOOT] Step 3: Memory");
    if let Some(mm) = MEMORY_MAP_REQUEST.response() {
        println!("[BOOT] Memory map: {} entries", mm.entries().len());
        memory::init(mm.entries(), hhdm_offset);
    } else { println!("[FATAL] Memory map failed"); loop { halt(); } }

    // Куча готова — включаем RAM-тень текстовой сетки консоли.
    framebuffer::after_heap_init();

    boot_marker("step 4: heap stress");
    println!("[BOOT] Step 4: Heap stress");
    heap_stress();
    boot_marker("step 4 done");
    boot_log::checkpoint();

    println!("[BOOT] Step 5: ACPI");
    crate::acpi::init();
    crate::acpi::smbios::init();

    println!("[BOOT] Step 5.5: Early clock");
    crate::timer::init_early();

    println!("[BOOT] Step 6: Keyboard");
    keyboard::init();
    input::init();
    devices::init();
    devices::virtio_block::probe_devices();

    println!("[BOOT] Step 7: Drivers (PCI+AHCI)");
    drivers::init();
    boot_log::checkpoint();

    println!("[BOOT] Step 7.5: Network");
    if let Some(mac) = crate::drivers::e1000::get_mac()
        .or_else(crate::drivers::rtl8139::get_mac)
        .or_else(crate::drivers::virtio_net::get_mac)
    {
        crate::net::init(mac);
    } else {
        println!("[NET] supported Ethernet controller not found; network not initialized");
    }

    println!("[BOOT] Step 8: Timer (RTC)");
    crate::timer::init();

    println!("[BOOT] Step 8.5: USB enumeration");
    // Перечисление USB отложено до таймера: на реальном железе оно занимает
    // секунды, а интервалы HID легче считать, когда время уже есть.
    crate::drivers::usb::xhci::enumerate_now();
    // EHCI: USB2-порты, назначенные этому контроллеру.
    crate::drivers::usb::ehci::enumerate_now();
    // UHCI: low/full-speed устройства (клавиатуры на USB2-портах чипсета).
    let uhci_found = crate::drivers::usb::uhci::enumerate();
    if uhci_found > 0 {
        println!("[UHCI] {} device(s) enumerated", uhci_found);
    }
    let usb_disks = crate::drivers::usb::storage::probe();
    if usb_disks > 0 {
        println!("[USB-STORAGE] {} disk(s) ready", usb_disks);
    }
    // The log sink and VFS must share the same physical disk registration.
    // Attach before VFS init so that early filesystem diagnostics can be saved.
    fs::init_block_devices();
    // Probe settings read-only before a dedicated log writer takes leases.
    let settings = boot_log::usb::CMDLINE.response()
        .map_or(Ok(None), |r| fs::settings::load(r.cmdline()));
    crate::boot_log::usb::attach();

    println!("[BOOT] Step 9: Filesystem");
    // init_filesystem сам монтирует единственный корневой RamFS в VFS.
    fs::init_filesystem();
    match settings.and_then(|record| record.map(|s| s.apply()).transpose()) {
        Ok(Some(())) => println!("[CONFIG] Settings restored"),
        Ok(None) => (),
        Err(e) => println!("[CONFIG] Using defaults ({:?})", e),
    }
    boot_log::checkpoint();
    boot_log::init();

    kernel::init();
    task::init();
    users::init();
    match fs::system_config::apply_users() {
        Ok(count) => println!("[CONFIG] Account metadata applied ({})", count),
        Err(error) => println!("[CONFIG] Default account metadata retained ({:?})", error),
    }

    let exec_addr_response = EXECUTABLE_ADDR_REQUEST.response();
    let (kernel_phys_base, kernel_virt_base) = match exec_addr_response {
        Some(addr) => (addr.physical_base, addr.virtual_base),
        None => {
            println!("[VMM] WARNING: ExecutableAddressRequest failed, using defaults");
            (0xffffffff80000000u64, 0xffffffff80000000u64)
        }
    };

    let (fb_virt, fb_size) = match FRAMEBUFFER_REQUEST.response() {
        Some(fb_resp) => match fb_resp.framebuffers().first() {
            Some(fb) => (fb.address() as u64, (fb.pitch as u64) * fb.height),
            None => (0, 0),
        },
        None => (0, 0),
    };
    let fb_phys = if fb_virt != 0 { fb_virt - hhdm_offset } else { 0 };

    let memory_map_entries = match MEMORY_MAP_REQUEST.response() {
        Some(mm) => mm.entries(),
        None => { println!("[FATAL] Memory map failed for VMM"); loop { halt(); } }
    };

    // GDT и IDT поднимаем ДО смены CR3: если новое адресное пространство
    // потеряет маппинг стека/фреймбуфера, мы получим внятный PAGE FAULT
    // с CR2/RIP вместо triple fault (тот самый «тихий» hang на ноутбуках).
    gdt::init();
    interrupts::init();

    // Регионы, которые обязаны пережить переключение CR3.
    let vmm_regions = vmm_region_checks();

    match memory::vmm::init(
        memory_map_entries, hhdm_offset, kernel_phys_base, kernel_virt_base, fb_phys, fb_size,
        &vmm_regions,
    ) {
        Some(_pml4_phys) => println!("[VMM] Initialization complete!"),
        None => { println!("[VMM] FATAL: Failed to initialize VMM!"); loop { halt(); } }
    }

    syscall::init();
    interrupts::enable();
    keyboard::post_init();

    // Проверяем, что IRQ-тики реально доставляются, и при необходимости
    // поднимаем LAPIC timer. Делается после interrupts::enable().
    crate::timer::post_init();

    // Disk handles are closed and IRQ clocks are running before DHCP starts.
    let profile = fs::settings::network();
    if profile != net::profile::Profile::Default {
        if !net::is_initialized() {
            println!("[CONFIG] No network device for {}", profile);
        } else {
            match net::apply_profile(profile) {
                Ok(()) => println!("[CONFIG] Network {} active {}", profile,
                    core::net::Ipv4Addr::from(net::get_local_ip())),
                Err(error) => println!("[CONFIG] Network setup failed {:?}", error),
            }
        }
    }

    // Диагностическая печать ожидающих клавиш и счётчика IRQ — помогает отладить
    // ситуацию, когда ввод в shell не доходит. Выводится один раз во время boot.
    keyboard::dump_pending();
    boot_log::checkpoint();

    println!("[DEBUG] Interrupts enabled, continuing boot...");

    framebuffer::with_boot_console(crate::drivers::virtio_gpu::try_switch_console);

    // Инициализация display manager
    crate::display::init();

    // Регистрация GOP бэкенда (Limine framebuffer)
    if let Some(fb_resp) = crate::FRAMEBUFFER_REQUEST.response() {
        if let Some(fb) = fb_resp.framebuffers().first() {
            crate::display::gop::register_from_framebuffer(fb);
        }
    }

    let console = match framebuffer::take_boot_console() {
        Some(console) => console,
        None => match FRAMEBUFFER_REQUEST.response() {
            Some(fb_resp) => match fb_resp.framebuffers().first() {
                Some(fb) => framebuffer::Console::new(fb),
                None => { println!("[FATAL] No framebuffer"); loop { halt(); } }
            },
            None => { println!("[FATAL] Framebuffer request failed"); loop { halt(); } }
        },
    };

    BootConsole { console }
}

/// Публичный редактор строк для доступа из команд (history и т.д.)
pub static LINE_EDITOR: Mutex<shell::LineEditor> = Mutex::new(shell::LineEditor::new());

/// Shell loop — используется и kernel::boot() и vibra.
/// Vibra может вызвать init() + shell_loop() или написать свой loop.
pub fn shell_loop(mut bc: BootConsole) -> ! {
    let mut console = bc.console;
    boot_marker("shell ready");

    // Boot закончен: с этого момента idle-цикл может дописывать лог на
    // носитель, но поиск приёмника троттлится, чтобы не блокировать ввод.
    crate::boot_log::mark_boot_finished();
    // Включаем журнал shell: дальше всё, что печатается в консоль
    // (prompt, команды, их вывод), попадает в /var/log/shell.log.
    crate::boot_log::session_begin();

    console.clear();
    console.print_colored("\n", framebuffer::COLOR_VIBRA_FG);
    console.print_colored("     __     ___ _           \n", framebuffer::COLOR_CYAN);
    console.print_colored("     \\ \\   / (_) |__  _ __ __ _ \n", framebuffer::COLOR_CYAN);
    console.print_colored("      \\ \\ / /| | '_ \\| '__/ _` |\n", framebuffer::COLOR_CYAN);
    console.print_colored("       \\ V / | | |_) | | | (_| |\n", framebuffer::COLOR_CYAN);
    console.print_colored("        \\_/  |_|_.__/|_|  \\__,_|\n", framebuffer::COLOR_CYAN);
    console.print("\n");
    console.print_colored("    Kernel v", framebuffer::COLOR_VIBRA_FG);
    console.print_colored(version::KERNEL_VERSION, framebuffer::COLOR_VIBRA_FG);
    console.print_colored(" \"", framebuffer::COLOR_VIBRA_FG);
    console.print_colored(version::KERNEL_CODENAME, framebuffer::COLOR_VIBRA_FG);
    console.print_colored("\"\n", framebuffer::COLOR_VIBRA_FG);
    console.print_colored("    Type 'help' for commands | Tab to autocomplete\n\n", framebuffer::COLOR_VIBRA_FG);

    // Маркер готовности консоли в COM1 — только для debug-сборки.
    // В release порт 0x3F8 не трогаем вовсе (см. serial.rs).
    #[cfg(feature = "serial-debug")]
    unsafe {
        core::arch::asm!("out dx, al", in("dx") 0x3F8u16, in("al") b'C', options(nostack, preserves_flags));
    }

    loop {
        // Опрос сетевых пакетов
        crate::net::poll_recv_once();
        crate::net::netlog::poll();

        let current_dir = fs::get_current_dir();
        let mut prompt_buf = [0u8; 128];
        let prompt_str = {
            let mut pos = 0;
            for b in b"vibra:" {
                if pos < prompt_buf.len() { prompt_buf[pos] = *b; pos += 1; }
            }
            for b in current_dir.as_bytes() {
                if pos < prompt_buf.len() { prompt_buf[pos] = *b; pos += 1; }
            }
            for b in b"> " {
                if pos < prompt_buf.len() { prompt_buf[pos] = *b; pos += 1; }
            }
            core::str::from_utf8(&prompt_buf[..pos]).unwrap_or("vibra> ")
        };
        let prompt_len = prompt_str.len();

        // Приглашение печатается только на актуальном экране: иначе оно
        // появится поверх недорисованного вывода команды.
        console.flush_if_due(true);
        // Команда могла закончить вывод без перевода строки (`cat` файла без
        // \n в конце, `echo -n`, обрезанный вывод). Тогда приглашение
        // печаталось поверх последней строки, и она «съедалась».
        if console.cursor_position().0 != 0 {
            console.put_char('\n');
        }
        console.print_colored(prompt_str, framebuffer::COLOR_VIBRA_PROMPT);

        let mut line_buffer = [0u8; 256];
        let line_len = {
            let mut editor = LINE_EDITOR.lock();
            editor.set_prompt(prompt_str);
            editor.set_prompt_color(framebuffer::COLOR_VIBRA_PROMPT);
            // Редактор рисует ввод backspace-последовательностями: на время
            // чтения строки журналы молчат, иначе транскрипт нечитаем.
            crate::boot_log::session_suspend();
            let line = editor.read_line(&mut console, prompt_len);
            crate::boot_log::session_resume();
            line_buffer[..line.len()].copy_from_slice(line.as_bytes());
            line.len()
        };
        let line = core::str::from_utf8(&line_buffer[..line_len]).unwrap_or("");
        let trimmed = line.trim();

        // Команда целиком попадает в журнал shell (/var/log/shell.log).
        crate::boot_log::session_line(trimmed);
        crate::boot_log::session_line("\n");

        if trimmed.is_empty() { continue; }

        let mut parts: [&str; 16] = [""; 16];
        let mut n_parts = 0usize;
        let mut words = trimmed.split_whitespace();
        for word in words.by_ref().take(parts.len()) {
            parts[n_parts] = word;
            n_parts += 1;
        }
        if words.next().is_some() {
            console.print_colored("Too many command arguments\n", framebuffer::COLOR_RED);
            continue;
        }

        if n_parts == 0 { continue; }

        let cmd_name = parts[0];
        let args = &parts[1..n_parts];

        if let Some(cmd) = commands::find_command(cmd_name) {
            // Единая подсказка для всех команд: `cmd --help` / `cmd -h`.
            if args.iter().take_while(|a| **a != "--").any(|a| *a == "--help" || *a == "-h") {
                console.print_colored("  ", framebuffer::COLOR_YELLOW);
                console.print_colored(cmd.name, framebuffer::COLOR_VIBRA_PROMPT);
                console.print_colored(" - ", framebuffer::COLOR_YELLOW);
                console.print_colored(cmd.help, framebuffer::COLOR_VIBRA_FG);
                console.put_char('\n');
                continue;
            }
            // Новый запуск команды не должен наследовать отмену от предыдущей.
            crate::reset_cancel();
            let _cancel_scope = cancel::begin();
            match (cmd.func)(args, &mut console) {
                CmdResult::Ok | CmdResult::Continue => {}
                CmdResult::Exit => {
                    console.print_colored("System halting...\n", framebuffer::COLOR_RED);
                    loop { halt(); }
                }
            }
        } else {
            console.print_colored("Unknown command: '", framebuffer::COLOR_RED);
            console.print(cmd_name);
            console.print_colored("'. Type 'help'.\n", framebuffer::COLOR_RED);
        }

        // Команда закончилась: досрочно дорисовываем экран, чтобы результат
        // был виден целиком, а не «до последнего обновления».
        console.flush_if_due(true);

        // Журнал дописывается после каждой команды, но только порциями по
        // 16 КиБ: полная перезапись 256 КиБ на каждую команду заметно
        // тормозила на реальном железе. Диск получает данные инкрементально.
        crate::boot_log::refresh_files();
        crate::boot_log::checkpoint();
    }
}

/// Ошибка аллокации: вместо невнятного `memory allocation of N bytes failed`
/// печатаем размер запроса, состояние кучи и результат проверки free-list.
///
/// На реальном железе именно этот путь падал при исчерпании кучи, и по
/// сообщению нельзя было понять, сколько памяти просили.
#[alloc_error_handler]
fn alloc_error(layout: core::alloc::Layout) -> ! {
    println!(
        "[HEAP] FATAL: allocation of {} bytes (align {}) failed",
        layout.size(),
        layout.align()
    );
    let (used, total) = memory::heap::stats();
    let (blocks, free, bad) = memory::heap::check();
    println!(
        "[HEAP] used {} / {} bytes, {} regions, {} free blocks, {} free bytes",
        used,
        total,
        memory::heap::region_count(),
        blocks,
        free
    );
    if let Some(addr) = bad {
        println!("[HEAP] free-list CORRUPT at {:#x}", addr);
    }
    panic!("kernel heap exhausted ({} bytes requested)", layout.size());
}

/// Запись без аллокаций: `format_args!` в `Console` пишет посимвольно.
struct NoAllocWriter<'a> {
    console: &'a mut framebuffer::Console,
}

impl core::fmt::Write for NoAllocWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for ch in s.chars() {
            self.console.put_char(ch);
        }
        Ok(())
    }
}

fn write_display(console: &mut framebuffer::Console, args: core::fmt::Arguments) {
    use core::fmt::Write;
    let _ = NoAllocWriter { console }.write_fmt(args);
}

/// Hex с фиксированной шириной 18 символов — без `alloc::format!`.
fn print_hex(console: &mut framebuffer::Console, value: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    console.print("0x");
    let mut started = false;
    for shift in (0..16).rev() {
        let digit = ((value >> (shift * 4)) & 0xF) as usize;
        if digit != 0 {
            started = true;
        }
        if started || shift == 0 {
            console.put_char(HEX[digit] as char);
        }
    }
    console.put_char('\n');
}

fn print_dec(console: &mut framebuffer::Console, mut value: usize) {
    let mut buf = [0u8; 20];
    let mut len = 0usize;
    if value == 0 {
        console.put_char('0');
        return;
    }
    while value > 0 && len < buf.len() {
        buf[len] = b'0' + (value % 10) as u8;
        value /= 10;
        len += 1;
    }
    while len > 0 {
        len -= 1;
        console.put_char(buf[len] as char);
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // Выводим в serial
    println!("\n!!! KERNEL PANIC !!!");
    let stack_pointer: u64;
    let rflags: u64;
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) stack_pointer, options(nomem, nostack, preserves_flags));
        core::arch::asm!("pushfq", "pop {}", out(reg) rflags, options(nomem, preserves_flags));
    }
    println!("[PANIC] RSP={:#018x} RFLAGS={:#018x}", stack_pointer, rflags);
    if let Some(location) = info.location() {
        println!("[PANIC] Location: {}:{}:{}", location.file(), location.line(), location.column());
    }
    println!("{}", info);

    // Экран: консоль без RAM-тени. `Console::new` аллоцирует Vec под сетку,
    // а паника вполне может случиться из-за испорченной кучи — тогда паника
    // рекурсивно упала бы в аллокаторе и отчёта не было бы вовсе.
    if let Some(fb) = FRAMEBUFFER_REQUEST
        .response()
        .and_then(|resp| resp.framebuffers().first())
    {
        let mut console = framebuffer::Console::new_unbuffered(fb);
        const SCREEN_BLUE: u32 = 0x001B4F8A;
        const PANEL_BLUE: u32 = 0x00123768;
        const TEXT_WHITE: u32 = 0x00FFFFFF;
        const TEXT_CYAN: u32 = 0x00C8E8FF;

        let width = console.fb_width();
        let height = console.fb_height();
        console.fill_rect(0, 0, width, height, SCREEN_BLUE);
        if width > 48 && height > 48 {
            console.fill_rect(24, 24, width - 48, height - 48, PANEL_BLUE);
        }

        console.set_cursor(5, 3);
        console.print_colored("VIBRA KERNEL STOP SCREEN\n\n", TEXT_WHITE);
        console.print_colored("The kernel stopped after an unrecoverable error.\n\n", TEXT_WHITE);
        console.print_colored("Stop code: KERNEL_PANIC\n", TEXT_CYAN);
        console.print_colored("Version: ", TEXT_CYAN);
        console.print(version::KERNEL_VERSION);
        console.print(" (");
        console.print(version::KERNEL_CODENAME);
        console.print(")\n");
        console.print_colored("RSP: ", TEXT_CYAN);
        print_hex(&mut console, stack_pointer);
        console.print_colored("RFLAGS: ", TEXT_CYAN);
        print_hex(&mut console, rflags);
        if let Some(location) = info.location() {
            console.print_colored("Location: ", TEXT_CYAN);
            console.print(location.file());
            console.print(":");
            print_dec(&mut console, location.line() as usize);
            console.print(":");
            print_dec(&mut console, location.column() as usize);
            console.print("\n");
        }
        console.print_colored("\nMessage:\n", TEXT_CYAN);
        write_display(&mut console, format_args!("{}", info));
        console.print_colored("\n\nThe system has halted. Restart the machine.\n", TEXT_WHITE);
    }

    // Persistent logging needs FAT ownership validation and may allocate DMA.
    // The panic diagnostic above is emitted through the emergency console.
    loop { halt(); }
}
