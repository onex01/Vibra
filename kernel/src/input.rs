// Unified Input Subsystem — унифицированные структуры событий ввода.
//
// Поддерживает: клавиатура (Key), мышь (MouseMove, MouseClick).
// В будущем: touch, gamepad.

use spin::Mutex;

/// Модификаторы клавиатуры
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub caps_lock: bool,
}

/// Событие клавиатуры
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub modifiers: KeyModifiers,
    pub pressed: bool, // true = нажатие, false = отпускание
}

/// Клавиша (расширенная версия keyboard::Key)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Space,
    // Стрелки
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    // Функциональные
    F(u8),
    // Цифры верхнего ряда
    Num(u8),
    // Специальные
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Unknown(u8),
}

impl From<crate::keyboard::Key> for Key {
    fn from(key: crate::keyboard::Key) -> Self {
        use crate::keyboard::Key as Legacy;

        match key {
            Legacy::Char('\x1B') => Self::Escape,
            Legacy::Char(' ') => Self::Space,
            Legacy::Char(c) => Self::Char(c),
            Legacy::Enter => Self::Enter,
            Legacy::Backspace => Self::Backspace,
            Legacy::Tab => Self::Tab,
            Legacy::Left | Legacy::WordLeft => Self::ArrowLeft,
            Legacy::Right | Legacy::WordRight => Self::ArrowRight,
            Legacy::Up => Self::ArrowUp,
            Legacy::Down => Self::ArrowDown,
            Legacy::Insert => Self::Insert,
            Legacy::Delete => Self::Delete,
            Legacy::Home => Self::Home,
            Legacy::End => Self::End,
            Legacy::PageUp => Self::PageUp,
            Legacy::PageDown => Self::PageDown,
            Legacy::F(n) => Self::F(n),
            Legacy::Unknown => Self::Unknown(0),
        }
    }
}

/// Событие мыши
#[derive(Debug, Clone, Copy)]
pub struct MouseMoveEvent {
    pub dx: i16,
    pub dy: i16,
}

/// Кнопка мыши
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Событие клика мыши
#[derive(Debug, Clone, Copy)]
pub struct MouseClickEvent {
    pub button: MouseButton,
    pub pressed: bool,
    pub x: i16,
    pub y: i16,
}

/// Все типы событий ввода
#[derive(Debug, Clone, Copy)]
pub enum InputEvent {
    Key(KeyEvent),
    MouseMove(MouseMoveEvent),
    MouseClick(MouseClickEvent),
}

/// Обработчик событий ввода
pub type InputHandler = fn(&InputEvent);

struct InputState {
    handlers: [Option<InputHandler>; 16],
    handler_count: usize,
}

static INPUT_STATE: Mutex<InputState> = Mutex::new(InputState {
    handlers: [None; 16],
    handler_count: 0,
});

/// Подписаться на события ввода
pub fn subscribe(handler: InputHandler) {
    crate::interrupts::without_interrupts(|| {
        let mut state = INPUT_STATE.lock();
        if state.handler_count < state.handlers.len() {
            let idx = state.handler_count;
            state.handlers[idx] = Some(handler);
            state.handler_count = idx + 1;
        }
    });
}

/// Отправить событие от источника без снимка модификаторов.
pub fn fire_key_event(key: Key, pressed: bool) {
    fire_key_event_with_modifiers(KeyEvent {
        key,
        modifiers: KeyModifiers::default(),
        pressed,
    });
}

pub(crate) fn fire_key_event_with_modifiers(event: KeyEvent) {
    dispatch(InputEvent::Key(event));
}

/// Отправить событие движения мыши
pub fn fire_mouse_move(dx: i16, dy: i16) {
    dispatch(InputEvent::MouseMove(MouseMoveEvent { dx, dy }));
}

/// Отправить событие клика мыши
pub fn fire_mouse_click(button: MouseButton, pressed: bool, x: i16, y: i16) {
    dispatch(InputEvent::MouseClick(MouseClickEvent { button, pressed, x, y }));
}

fn dispatch(event: InputEvent) {
    // Колбэк может подписать другой обработчик. Не держим лок при вызове.
    let handlers = crate::interrupts::without_interrupts(|| INPUT_STATE.lock().handlers);
    for handler in handlers.into_iter().flatten() {
        handler(&event);
    }
}

/// Инициализация подсистемы ввода
pub fn init() {
    crate::println!("[INPUT] Input subsystem initialized");
}
