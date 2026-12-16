// PS/2 keyboard driver (i8042 / 8042-compatible controller).
//
// Почему драйвер выглядит именно так:
//   * На ноутбуках клавиатура почти всегда висит на i8042 (EC), а не на USB.
//     Прошивка может оставить scanning выключенным, IRQ1 замаскированным или
//     перенаправленным на IOAPIC — поэтому одного IRQ-пути недостаточно.
//   * `poll_key()` дополнительно опрашивает порт 0x64 (polling fallback):
//     ввод продолжает работать, даже если прерывания не доходят.
//   * Контроллер может не принять бит translation (config byte bit 6). Тогда
//     клавиатура отдаёт Scan Code Set 2 — драйвер декодирует и его.
//   * Никакого `println!` из ISR: serial/framebuffer используют spin-локи,
//     и печать из прерывания вешает машину, если лок уже взят основным кодом.

use crate::{input, println};
use spin::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Left,
    Right,
    Up,
    Down,
    /// Insert (E0 52).
    Insert,
    /// Delete (E0 53).
    Delete,
    /// Home (E0 47) — начало строки.
    Home,
    /// End (E0 4F).
    End,
    /// Page Up (E0 49).
    PageUp,
    /// Page Down (E0 51).
    PageDown,
    /// Ctrl+стрелка: переход по словам (в shell — по словам строки).
    WordLeft,
    WordRight,
    /// Function key number (1–12).
    F(u8),
    Unknown,
}

const PS2_DATA: u16 = 0x60;
const PS2_STATUS: u16 = 0x64;
const PS2_COMMAND: u16 = 0x64;
const OUTPUT_FULL: u8 = 0x01;
const AUX_DATA: u8 = 0x20;

/// Ответы/служебные байты клавиатуры, которые не являются сканкодами.
const KBD_ACK: u8 = 0xFA;
const KBD_RESEND: u8 = 0xFE;
const KBD_ECHO: u8 = 0xEE;
const KBD_SELF_TEST_OK: u8 = 0xAA;
const KBD_OVERRUN: u8 = 0xFF;
const KBD_ERROR: u8 = 0x00;

const QUEUE_LEN: usize = 64;
const DRAIN_BUDGET: usize = 32;
const IO_SPIN_LIMIT: u32 = 200_000;
const BACKSPACE_DELAY_MS: u64 = 400;
const BACKSPACE_PERIOD_MS: u64 = 50;

const LEFT_SHIFT: u8 = 1 << 0;
const RIGHT_SHIFT: u8 = 1 << 1;
const LEFT_CTRL: u8 = 1 << 2;
const RIGHT_CTRL: u8 = 1 << 3;
const LEFT_ALT: u8 = 1 << 4;
const RIGHT_ALT: u8 = 1 << 5;
const CAPS_KEY: u8 = 1 << 6;

struct Ps2Event {
    key: Key,
    modifiers: input::KeyModifiers,
    pressed: bool,
}

struct KeyboardState {
    queue: [u8; QUEUE_LEN],
    head: usize,
    tail: usize,

    held_modifiers: u8,
    caps: bool,
    backspace_down: bool,
    backspace_deadline: Option<u64>,

    /// Префикс E0 (расширенная клавиша).
    extended: bool,
    /// Префикс F0 (release в Scan Code Set 2).
    release: bool,
    /// Остаток многобайтной E1-последовательности Pause.
    pause_bytes: u8,
    /// true — контроллер отдаёт Scan Code Set 2 без трансляции в Set 1.
    scan_set2: bool,

    present: bool,
    config: u8,
    irq_count: u64,
    dropped: u64,
}

impl KeyboardState {
    const fn new() -> Self {
        KeyboardState {
            queue: [0; QUEUE_LEN],
            head: 0,
            tail: 0,
            held_modifiers: 0,
            caps: false,
            backspace_down: false,
            backspace_deadline: None,
            extended: false,
            release: false,
            pause_bytes: 0,
            scan_set2: false,
            present: false,
            config: 0,
            irq_count: 0,
            dropped: 0,
        }
    }

    fn push_scancode(&mut self, scancode: u8) {
        let next = (self.head + 1) % QUEUE_LEN;
        if next != self.tail {
            self.queue[self.head] = scancode;
            self.head = next;
        } else {
            // У очереди больше нет надёжной границы пакета: старый make может
            // вновь «зажать» клавишу, если парный break оказался потерян.
            self.dropped = self.dropped.wrapping_add(self.queued() as u64 + 1);
            self.tail = self.head;
            self.reset_stream();
        }
    }

    fn reset_stream(&mut self) {
        self.held_modifiers = 0;
        self.backspace_down = false;
        self.backspace_deadline = None;
        self.extended = false;
        self.release = false;
        self.pause_bytes = 0;
    }

    fn modifiers(&self) -> input::KeyModifiers {
        input::KeyModifiers {
            shift: self.held_modifiers & (LEFT_SHIFT | RIGHT_SHIFT) != 0,
            ctrl: self.held_modifiers & (LEFT_CTRL | RIGHT_CTRL) != 0,
            alt: self.held_modifiers & (LEFT_ALT | RIGHT_ALT) != 0,
            caps_lock: self.caps,
        }
    }

    fn pop_scancode(&mut self) -> Option<u8> {
        if self.head == self.tail {
            None
        } else {
            let sc = self.queue[self.tail];
            self.tail = (self.tail + 1) % QUEUE_LEN;
            Some(sc)
        }
    }

    fn queued(&self) -> usize {
        if self.head >= self.tail {
            self.head - self.tail
        } else {
            QUEUE_LEN - self.tail + self.head
        }
    }

    /// Достаёт следующее событие, сохраняя состояние между опросами.
    fn next_event(&mut self, now: u64) -> Option<Ps2Event> {
        loop {
            let sc = self.pop_scancode()?;
            match sc {
                KBD_ACK | KBD_RESEND | KBD_ECHO => continue,
                KBD_OVERRUN | KBD_ERROR => {
                    self.reset_stream();
                    continue;
                }
                // 0xAA — это и «self-test passed» (set 2), и break-код левого
                // Shift в set 1.
                KBD_SELF_TEST_OK if self.scan_set2 => {
                    self.reset_stream();
                    self.caps = false;
                    continue;
                }
                _ => {}
            }

            if self.pause_bytes != 0 {
                self.pause_bytes -= 1;
                continue;
            }
            if sc == 0xE1 {
                self.pause_bytes = if self.scan_set2 { 7 } else { 5 };
                self.extended = false;
                self.release = false;
                continue;
            }
            if sc == 0xE0 {
                self.extended = true;
                continue;
            }
            if self.scan_set2 && sc == 0xF0 {
                self.release = true;
                continue;
            }

            let extended = core::mem::take(&mut self.extended);
            let (code, released) = if self.scan_set2 {
                (sc, core::mem::take(&mut self.release))
            } else {
                (sc & 0x7F, sc & 0x80 != 0)
            };
            if self.update_modifier(code, extended, released) {
                continue;
            }

            let modifiers = self.modifiers();
            let Some(key) = self.decode_key(code, extended, modifiers) else {
                continue;
            };
            if key == Key::Backspace {
                let pressed = !released;
                if pressed == self.backspace_down {
                    // Повторные аппаратные make и лишние break не создают событий.
                    continue;
                }
                self.backspace_down = pressed;
                self.backspace_deadline =
                    pressed.then(|| now.saturating_add(BACKSPACE_DELAY_MS));
            }
            if !released && is_cancel_key(key) {
                self.backspace_deadline = None;
            }
            return Some(Ps2Event { key, modifiers, pressed: !released });
        }
    }

    fn take_repeat(&mut self, now: u64) -> Option<Ps2Event> {
        if self.queued() != 0 || self.extended || self.release || self.pause_bytes != 0 {
            return None;
        }
        if now < self.backspace_deadline? {
            return None;
        }
        // Не накапливаем пропущенные повторы при долгой паузе между опросами.
        self.backspace_deadline = Some(now.saturating_add(BACKSPACE_PERIOD_MS));
        Some(Ps2Event { key: Key::Backspace, modifiers: self.modifiers(), pressed: true })
    }

    fn update_modifier(&mut self, code: u8, extended: bool, released: bool) -> bool {
        let bit = match (self.scan_set2, extended, code) {
            (false, false, 0x2A) | (true, false, 0x12) => LEFT_SHIFT,
            (false, false, 0x36) | (true, false, 0x59) => RIGHT_SHIFT,
            (false, false, 0x1D) | (true, false, 0x14) => LEFT_CTRL,
            (false, true, 0x1D) | (true, true, 0x14) => RIGHT_CTRL,
            (false, false, 0x38) | (true, false, 0x11) => LEFT_ALT,
            (false, true, 0x38) | (true, true, 0x11) => RIGHT_ALT,
            (false, false, 0x3A) | (true, false, 0x58) => CAPS_KEY,
            _ => return false,
        };
        if released {
            self.held_modifiers &= !bit;
        } else {
            if bit == CAPS_KEY && self.held_modifiers & CAPS_KEY == 0 {
                self.caps = !self.caps;
            }
            self.held_modifiers |= bit;
        }
        true
    }

    fn decode_key(&self, code: u8, extended: bool, modifiers: input::KeyModifiers) -> Option<Key> {
        if extended {
            return Some(match (self.scan_set2, code) {
                (false, 0x4B) | (true, 0x6B) => if modifiers.ctrl { Key::WordLeft } else { Key::Left },
                (false, 0x4D) | (true, 0x74) => if modifiers.ctrl { Key::WordRight } else { Key::Right },
                (false, 0x48) | (true, 0x75) => Key::Up,
                (false, 0x50) | (true, 0x72) => Key::Down,
                (false, 0x47) | (true, 0x6C) => Key::Home,
                (false, 0x4F) | (true, 0x69) => Key::End,
                (false, 0x49) | (true, 0x7D) => Key::PageUp,
                (false, 0x51) | (true, 0x7A) => Key::PageDown,
                (false, 0x52) | (true, 0x70) => Key::Insert,
                (false, 0x53) | (true, 0x71) => Key::Delete,
                (false, 0x1C) | (true, 0x5A) => Key::Enter, // keypad Enter
                _ => return None,
            });
        }

        const SET2_FUNCTION_KEYS: [u8; 12] = [
            0x05, 0x06, 0x04, 0x0C, 0x03, 0x0B, 0x83, 0x0A, 0x01, 0x09, 0x78, 0x07,
        ];
        let function = if self.scan_set2 {
            SET2_FUNCTION_KEYS.iter().position(|&sc| code == sc).map(|i| i as u8 + 1)
        } else {
            match code {
                0x3B..=0x44 => Some(code - 0x3B + 1),
                0x57..=0x58 => Some(code - 0x57 + 11),
                _ => None,
            }
        };
        if let Some(number) = function {
            return Some(Key::F(number));
        }

        let ch = if self.scan_set2 { set2_char(code)? } else { set1_char(code)? };
        Some(Self::translate(ch, modifiers))
    }

    fn translate(ch: char, modifiers: input::KeyModifiers) -> Key {
        if modifiers.ctrl && ch.is_ascii_alphabetic() {
            return Key::Char((ch.to_ascii_lowercase() as u8 - b'a' + 1) as char);
        }
        let ch = if ch.is_ascii_alphabetic() {
            if modifiers.caps_lock ^ modifiers.shift {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            }
        } else if modifiers.shift {
            shift_symbol(ch)
        } else {
            ch
        };

        match ch {
            '\n' => Key::Enter,
            '\x08' => Key::Backspace,
            '\t' => Key::Tab,
            _ => Key::Char(ch),
        }
    }
}

fn is_cancel_key(key: Key) -> bool {
    matches!(key, Key::Char('\x03' | '\x1A'))
}

impl Ps2Event {
    fn publish(self) -> Option<Key> {
        // Ctrl+C/Z оставляют прежний контракт: делают отмену видимой сразу
        // и возвращают управляющий символ потребителю клавиш.
        if self.pressed && is_cancel_key(self.key) {
            crate::request_cancel();
        }
        input::fire_key_event_with_modifiers(input::KeyEvent {
            key: self.key.into(),
            modifiers: self.modifiers,
            pressed: self.pressed,
        });
        self.pressed.then_some(self.key)
    }
}

/// US-раскладка: символ при нажатом Shift.
pub(crate) fn shift_symbol(ch: char) -> char {
    match ch {
        '1' => '!', '2' => '@', '3' => '#', '4' => '$', '5' => '%',
        '6' => '^', '7' => '&', '8' => '*', '9' => '(', '0' => ')',
        '-' => '_', '=' => '+', '[' => '{', ']' => '}', '\\' => '|',
        ';' => ':', '\'' => '"', '`' => '~', ',' => '<', '.' => '>',
        '/' => '?',
        other => other,
    }
}

/// Scan Code Set 1 (после трансляции контроллером), make-код.
fn set1_char(code: u8) -> Option<char> {
    Some(match code {
        0x01 => '\x1B',
        0x02 => '1', 0x03 => '2', 0x04 => '3', 0x05 => '4', 0x06 => '5',
        0x07 => '6', 0x08 => '7', 0x09 => '8', 0x0A => '9', 0x0B => '0',
        0x0C => '-', 0x0D => '=',
        0x0E => '\x08',
        0x0F => '\t',
        0x10 => 'q', 0x11 => 'w', 0x12 => 'e', 0x13 => 'r', 0x14 => 't',
        0x15 => 'y', 0x16 => 'u', 0x17 => 'i', 0x18 => 'o', 0x19 => 'p',
        0x1A => '[', 0x1B => ']',
        0x1C => '\n',
        0x1E => 'a', 0x1F => 's', 0x20 => 'd', 0x21 => 'f', 0x22 => 'g',
        0x23 => 'h', 0x24 => 'j', 0x25 => 'k', 0x26 => 'l', 0x27 => ';',
        0x28 => '\'', 0x29 => '`',
        0x2B => '\\',
        0x2C => 'z', 0x2D => 'x', 0x2E => 'c', 0x2F => 'v', 0x30 => 'b',
        0x31 => 'n', 0x32 => 'm', 0x33 => ',', 0x34 => '.', 0x35 => '/',
        0x39 => ' ',
        _ => return None,
    })
}

/// Scan Code Set 2, make-код (без префиксов E0/F0).
fn set2_char(code: u8) -> Option<char> {
    Some(match code {
        0x76 => '\x1B',
        0x16 => '1', 0x1E => '2', 0x26 => '3', 0x25 => '4', 0x2E => '5',
        0x36 => '6', 0x3D => '7', 0x3E => '8', 0x46 => '9', 0x45 => '0',
        0x4E => '-', 0x55 => '=',
        0x66 => '\x08',
        0x0D => '\t',
        0x15 => 'q', 0x1D => 'w', 0x24 => 'e', 0x2D => 'r', 0x2C => 't',
        0x35 => 'y', 0x3C => 'u', 0x43 => 'i', 0x44 => 'o', 0x4D => 'p',
        0x54 => '[', 0x5B => ']',
        0x5A => '\n',
        0x1C => 'a', 0x1B => 's', 0x23 => 'd', 0x2B => 'f', 0x34 => 'g',
        0x33 => 'h', 0x3B => 'j', 0x42 => 'k', 0x4B => 'l', 0x4C => ';',
        0x52 => '\'', 0x0E => '`',
        0x5D => '\\',
        0x1A => 'z', 0x22 => 'x', 0x21 => 'c', 0x2A => 'v', 0x32 => 'b',
        0x31 => 'n', 0x3A => 'm', 0x41 => ',', 0x49 => '.', 0x4A => '/',
        0x29 => ' ',
        _ => return None,
    })
}

static KEYBOARD_STATE: Mutex<KeyboardState> = Mutex::new(KeyboardState::new());

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    core::arch::asm!("in al, dx", out("al") val, in("dx") port, options(nostack, preserves_flags));
    val
}

#[inline]
unsafe fn outb(port: u16, val: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") val, options(nostack, preserves_flags));
}

#[inline]
unsafe fn io_wait() {
    outb(0x80, 0);
}

/// Ждём, пока входной буфер контроллера опустеет (status bit 1 == 0).
unsafe fn wait_input_empty() -> bool {
    for _ in 0..IO_SPIN_LIMIT {
        if inb(PS2_STATUS) & 0x02 == 0 {
            return true;
        }
    }
    false
}

/// Ждём данные от контроллера (status bit 0 == 1).
unsafe fn wait_output_full() -> bool {
    for _ in 0..IO_SPIN_LIMIT {
        if inb(PS2_STATUS) & 0x01 != 0 {
            return true;
        }
    }
    false
}

unsafe fn write_command(cmd: u8) -> bool {
    if !wait_input_empty() {
        return false;
    }
    outb(PS2_COMMAND, cmd);
    true
}

unsafe fn write_data(data: u8) -> bool {
    if !wait_input_empty() {
        return false;
    }
    outb(PS2_DATA, data);
    true
}

unsafe fn read_data() -> Option<u8> {
    if wait_output_full() {
        Some(inb(PS2_DATA))
    } else {
        None
    }
}

/// Читает и отбрасывает всё, что уже лежит в выходном буфере.
unsafe fn flush() -> usize {
    let mut count = 0;
    for _ in 0..64 {
        if inb(PS2_STATUS) & 0x01 == 0 {
            break;
        }
        inb(PS2_DATA);
        count += 1;
    }
    count
}

/// Команда самой клавиатуре (через порт данных) с ожиданием ACK.
unsafe fn keyboard_command(cmd: u8) -> bool {
    for _ in 0..3 {
        if !write_data(cmd) {
            return false;
        }
        for _ in 0..IO_SPIN_LIMIT {
            if inb(PS2_STATUS) & 0x01 == 0 {
                continue;
            }
            match inb(PS2_DATA) {
                KBD_ACK => return true,
                KBD_RESEND => break, // отправим ещё раз
                _ => {}              // эхо/мусор — игнорируем
            }
        }
    }
    false
}

/// Есть ли вообще контроллер: 0xFF на обоих портах означает «нет устройства».
fn controller_present() -> bool {
    unsafe {
        let status = inb(PS2_STATUS);
        let data = inb(PS2_DATA);
        status != 0xFF || data != 0xFF
    }
}

pub fn init() {
    if !controller_present() {
        println!("[KEYBOARD] no i8042 controller (ports 0x60/0x64 read 0xff) — PS/2 disabled");
        return;
    }

    if !crate::acpi::has_8042() {
        println!("[KEYBOARD] ACPI FADT reports no 8042; probing the controller anyway");
    }

    unsafe {
        // Чистое состояние: выключаем оба порта, затем сбрасываем контроллер.
        flush();
        write_command(0xAD); // disable keyboard port
        write_command(0xA7); // disable aux (mouse) port
        flush();

        if write_command(0xAA) {
            // self-test; на части ноутбучных EC команда не поддерживается
            if let Some(result) = read_data() {
                if result == 0x55 {
                    println!("[KEYBOARD] i8042 self-test OK");
                } else {
                    println!("[KEYBOARD] i8042 self-test returned {:#x} (continuing)", result);
                }
            }
        }
        flush();

        // Configuration byte: IRQ1, system flag, translation Set2 -> Set1,
        // часы клавиатуры и мыши не заблокированы.
        let mut config = 0u8;
        if write_command(0x20) {
            if let Some(value) = read_data() {
                config = value;
            }
        }
        let previous = config;
        config |= 0x01; // IRQ1 enable
        config |= 0x04; // system flag
        config |= 0x40; // translation to Scan Code Set 1
        config &= !0x08; // ignore-keyboard-clock = 0
        config &= !0x10; // keyboard clock enabled
        config &= !0x20; // aux clock enabled (PS/2 mouse продолжит работать)

        let written = write_command(0x60) && write_data(config);
        let mut applied = config;
        if written {
            // Проверяем, что контроллер принял translation: иначе Set 2.
            if write_command(0x20) {
                if let Some(value) = read_data() {
                    applied = value;
                }
            }
        }

        // Включаем порт клавиатуры и scanning.
        write_command(0xAE);
        io_wait();
        flush();
        let scanning = keyboard_command(0xF4);
        flush();

        let mut state = KEYBOARD_STATE.lock();
        state.present = true;
        state.config = applied;
        state.scan_set2 = applied & 0x40 == 0;

        println!(
            "[KEYBOARD] i8042 ready: cfg {:#x} -> {:#x}, scan set {}, scanning {}",
            previous,
            applied,
            if state.scan_set2 { 2 } else { 1 },
            if scanning { "enabled" } else { "NOT enabled" }
        );
        if state.scan_set2 {
            println!("[KEYBOARD] translation bit not applied — decoding Scan Code Set 2");
        }
    }
}

/// Повторная настройка после PIC remap / IDT setup.
/// Вызывается из `init()` уже с включёнными прерываниями.
pub fn post_init() {
    let info = crate::interrupts::without_interrupts(|| unsafe {
        let scan_set2 = {
            let state = KEYBOARD_STATE.lock();
            if !state.present {
                return None;
            }
            state.scan_set2
        };
        // IRQ1 не должен успеть забрать ACK из порта данных.
        // Включаем scanning ещё раз: некоторые EC сбрасывают его при self-test.
        if !keyboard_command(0xF4) {
            write_command(0xAE);
            io_wait();
        }

        // Убираем накопившийся мусор, чтобы первая клавиша не «потерялась».
        let flushed = flush();
        let status = inb(PS2_STATUS);
        // На случай, если прошивка оставила IRQ1 замаскированным.
        crate::interrupts::pic::unmask_irq1();
        Some((status, scan_set2, flushed))
    });
    if let Some((status, scan_set2, flushed)) = info {
        println!(
            "[KEYBOARD] IRQ1 unmasked, status={:#x}, scan set {}, flushed {} byte(s)",
            status,
            if scan_set2 { 2 } else { 1 },
            flushed
        );
    }
}

/// Вызывается из IRQ1 или IRQ12 с выключенными прерываниями.
pub(crate) fn handle_interrupt(irq: u8) {
    let mut state = KEYBOARD_STATE.lock();
    if state.present {
        if irq == 1 {
            state.irq_count = state.irq_count.wrapping_add(1);
        }
        drain_controller(&mut state);
    }
}

/// Общий runtime-приёмник для обоих IRQ и polling fallback. Status и data
/// читаются парой, с выключенными IRQ и под одним локом в обоих путях.
fn drain_controller(state: &mut KeyboardState) {
    drain_output(
        state,
        || unsafe { inb(PS2_STATUS) },
        || unsafe { inb(PS2_DATA) },
        crate::devices::ps2_mouse::receive_byte,
    );
}

fn drain_output(
    state: &mut KeyboardState,
    mut read_status: impl FnMut() -> u8,
    mut read_data: impl FnMut() -> u8,
    mut receive_aux: impl FnMut(u8),
) {
    // Не останавливаемся на AUX: пока этот байт в OBF, за ним могут ждать
    // сканкоды, а IRQ12 не обязательно доставляется.
    for _ in 0..DRAIN_BUDGET {
        let status = read_status();
        if status == 0xFF || status & OUTPUT_FULL == 0 {
            break;
        }
        let data = read_data();
        if status & AUX_DATA == 0 {
            state.push_scancode(data);
        } else {
            receive_aux(data);
        }
    }
}

pub fn poll_key() -> Option<Key> {
    pop_back().or_else(poll_fresh_key)
}

pub(crate) fn poll_fresh_key() -> Option<Key> {
    if let Some(key) = pop_hid().or_else(poll_ps2) {
        return Some(key);
    }

    // USB MMIO-ожидания идут с включёнными прерываниями.
    crate::drivers::usb::xhci::poll_keyboard();
    crate::drivers::usb::uhci::poll_keyboard();
    if let Some(key) = pop_hid() {
        return Some(key);
    }

    let now = crate::timer::uptime_ms();
    // Пока USB опрашивался, мог прийти break или Ctrl+C/Z. Не выдаём
    // синтетическую клавишу перед байтами, уже принятыми контроллером.
    let repeat = crate::interrupts::without_interrupts(|| {
        let mut state = KEYBOARD_STATE.lock();
        if !state.present {
            return None;
        }
        drain_controller(&mut state);
        state.take_repeat(now)
    });
    repeat.and_then(Ps2Event::publish)
}

fn poll_ps2() -> Option<Key> {
    let now = crate::timer::uptime_ms();
    for i in 0..QUEUE_LEN {
        let event = crate::interrupts::without_interrupts(|| {
            let mut state = KEYBOARD_STATE.lock();
            if !state.present {
                return None;
            }
            if i == 0 {
                // Polling fallback: работает и без доставки IRQ1.
                drain_controller(&mut state);
            }
            state.next_event(now)
        })?;
        // События отпускания нужны подписчикам, но не legacy Key API.
        // Обработчики вызываются после снятия лока и восстановления IF.
        if let Some(key) = event.publish() {
            return Some(key);
        }
    }
    None
}

fn pop_hid() -> Option<Key> {
    crate::interrupts::without_interrupts(|| {
        let mut hid_q = HID_QUEUE.lock();
        if !hid_q.is_empty() {
            return Some(hid_q.remove(0));
        }
        None
    })
}

use alloc::vec::Vec;
// Очередь для внешней (USB/HID) инъекции клавиш
static HID_QUEUE: Mutex<Vec<Key>> = Mutex::new(Vec::new());

/// Внедрить `Key` из внешнего источника (USB/HID). Безопасно вызывать из драйвера.
pub fn inject_key(k: Key) {
    let mut q = HID_QUEUE.lock();
    q.push(k);
}

/// Клавиши, прочитанные длинной командой, но не являющиеся отменой.
///
/// `poll_cancel()` обязан забирать ввод, чтобы увидеть Ctrl+C. Раньше он
/// просто выбрасывал остальные клавиши: набранный во время `cat`/`tree`
/// текст терялся (в тесте команда `diag ...` приходила как `iag ...`).
/// Теперь всё, что не отмена, возвращается в очередь ввода.
static TYPEAHEAD: Mutex<Vec<Key>> = Mutex::new(Vec::new());
const TYPEAHEAD_MAX: usize = 64;

pub fn push_back(key: Key) {
    let mut q = TYPEAHEAD.lock();
    if q.len() < TYPEAHEAD_MAX {
        q.push(key);
    }
}

/// Забрать клавишу, отложенную `poll_cancel()`.
pub(crate) fn pop_back() -> Option<Key> {
    let mut q = TYPEAHEAD.lock();
    if q.is_empty() {
        None
    } else {
        Some(q.remove(0))
    }
}

/// Снимок состояния драйвера для `diag keyboard`.
#[derive(Debug, Clone, Copy)]
pub struct KeyboardStatus {
    pub present: bool,
    pub config: u8,
    pub scan_set2: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub irq_count: u64,
    pub dropped: u64,
    pub queued: usize,
    pub hid_queued: usize,
}

pub fn status() -> KeyboardStatus {
    // Лок KEYBOARD_STATE делится с IRQ1: без cli возможен дедлок, если
    // прерывание придёт между lock() и drop().
    crate::interrupts::without_interrupts(|| {
        let state = KEYBOARD_STATE.lock();
        let hid_queued = HID_QUEUE.lock().len();
        let modifiers = state.modifiers();
        KeyboardStatus {
            present: state.present,
            config: state.config,
            scan_set2: state.scan_set2,
            shift: modifiers.shift,
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            irq_count: state.irq_count,
            dropped: state.dropped,
            queued: state.queued(),
            hid_queued,
        }
    })
}

/// Debug: состояние очередей на момент завершения boot.
/// Намеренно не опрашивает железо: первый `poll_key()` из shell запускает
/// ленивое перечисление USB уже после старта таймера.
pub fn dump_pending() {
    let state = status();
    println!(
        "[KEYBOARD] IRQ count = {}, queued PS/2 = {}, USB HID = {}",
        state.irq_count, state.queued, state.hid_queued
    );
}

pub fn irq_count() -> u64 {
    // Лок делится с IRQ1: без cli прерывание между lock() и drop() повесит
    // машину на том же локе.
    crate::interrupts::without_interrupts(|| KEYBOARD_STATE.lock().irq_count)
}




