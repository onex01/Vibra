//! Run with `bash .ci/run bash scripts/host-test.sh --test ps2_keyboard`.
#![allow(dead_code)]

extern crate alloc;
pub use std::println;

use std::cell::Cell;

thread_local! {
    static CANCELLED: Cell<bool> = const { Cell::new(false) };
}

fn request_cancel() {
    CANCELLED.set(true);
}

mod interrupts {
    pub fn without_interrupts<T>(f: impl FnOnce() -> T) -> T {
        f()
    }
    pub mod pic {
        pub unsafe fn unmask_irq1() {
            unreachable!("unexpected PIC access");
        }
    }
}

mod acpi {
    pub fn has_8042() -> bool {
        unreachable!("unexpected ACPI access");
    }
}

mod timer {
    pub fn uptime_ms() -> u64 {
        unreachable!("tests inject time into the decoder");
    }
}

mod drivers {
    pub mod usb {
        pub mod xhci {
            pub fn poll_keyboard() {
                unreachable!("unexpected USB access");
            }
        }
        pub use xhci as uhci;
    }
}

mod devices {
    pub mod ps2_mouse {
        pub fn receive_byte(_: u8) {
            unreachable!("tests inject an AUX receiver");
        }
    }
}

#[path = "../../../kernel/src/input.rs"]
mod input;

mod keyboard {
    include!("../../../kernel/src/keyboard.rs");

    #[test]
    fn shared_output_routes_aux_before_and_between_keyboard_bytes() {
        let mut state = KeyboardState::new();
        // An AUX packet can be split by a keyboard make/break. Use an AUX
        // payload equal to a key's make code to catch accidental decoding.
        let output = [
            (0x21, 0x08), (0x01, 0x1e), (0x21, 0x30),
            (0x01, 0x9e), (0x21, 0x9e),
        ];
        let pos = std::cell::Cell::new(0);
        let mut aux = Vec::new();
        drain_output(
            &mut state,
            || output.get(pos.get()).map_or(0, |pair| pair.0),
            || {
                let i = pos.get();
                pos.set(i + 1);
                output[i].1
            },
            |byte| aux.push(byte),
        );
        assert_eq!(aux, [0x08, 0x30, 0x9e]);
        assert_stroke(feed(&mut state, &[], 0), Key::Char('a'));
    }

    #[test]
    fn shared_output_never_reads_empty_bus_and_bounds_a_stuck_full_buffer() {
        let mut state = KeyboardState::new();
        for status in [0, AUX_DATA, 0xFF] {
            drain_output(&mut state, || status, || panic!("invalid read"), |_| unreachable!());
        }
        let mut aux_bytes = 0;
        drain_output(&mut state, || OUTPUT_FULL | AUX_DATA, || 0x08, |_| aux_bytes += 1);
        assert_eq!(aux_bytes, DRAIN_BUDGET);
        assert_eq!(state.queued(), 0);
    }

    fn feed(state: &mut KeyboardState, codes: &[u8], now: u64) -> Vec<Ps2Event> {
        for &code in codes {
            state.push_scancode(code);
        }
        core::iter::from_fn(|| state.next_event(now)).collect()
    }

    fn stroke(state: &mut KeyboardState, code: u8, extended: bool, now: u64) -> Vec<Ps2Event> {
        let prefix = if extended { &[0xE0][..] } else { &[] };
        let mut events = feed(state, prefix, now);
        events.extend(feed(state, &[code], now));
        events.extend(feed(state, prefix, now));
        if state.scan_set2 {
            events.extend(feed(state, &[0xF0], now));
        }
        let break_code = if state.scan_set2 { code } else { code | 0x80 };
        events.extend(feed(state, &[break_code], now));
        events
    }

    fn assert_stroke(events: Vec<Ps2Event>, expected: Key) {
        let shape: Vec<_> = events.into_iter().map(|event| (event.key, event.pressed)).collect();
        assert_eq!(shape, [(expected, true), (expected, false)]);
    }

    #[test]
    fn navigation_and_function_keys_make_and_break_both_sets() {
        let nav = [
            (0x52, 0x70, Key::Insert), (0x53, 0x71, Key::Delete),
            (0x47, 0x6C, Key::Home), (0x4F, 0x69, Key::End),
            (0x49, 0x7D, Key::PageUp), (0x51, 0x7A, Key::PageDown),
            (0x4B, 0x6B, Key::Left), (0x4D, 0x74, Key::Right),
            (0x48, 0x75, Key::Up), (0x50, 0x72, Key::Down),
        ];
        let set1_f = [0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58];
        let set2_f = [0x05, 0x06, 0x04, 0x0C, 0x03, 0x0B, 0x83, 0x0A, 0x01, 0x09, 0x78, 0x07];
        for set2 in [false, true] {
            let mut state = KeyboardState { scan_set2: set2, ..KeyboardState::new() };
            for (set1, raw, key) in nav {
                assert_stroke(stroke(&mut state, if set2 { raw } else { set1 }, true, 0), key);
            }
            for (i, code) in (if set2 { set2_f } else { set1_f }).into_iter().enumerate() {
                assert_stroke(stroke(&mut state, code, false, 0), Key::F(i as u8 + 1));
            }
        }
    }

    #[test]
    fn modifier_sides_are_independent_and_caps_toggles_on_make_edge() {
        for set2 in [false, true] {
            let mut state = KeyboardState { scan_set2: set2, ..KeyboardState::new() };
            let (shift, both_shift_release_left, release_right_shift, caps, caps_up, a) = if set2 {
                (&[0x12, 0x59][..], &[0xF0, 0x12][..], &[0xF0, 0x59][..], 0x58, &[0xF0, 0x58][..], 0x1C)
            } else {
                (&[0x2A, 0x36][..], &[0xAA][..], &[0xB6][..], 0x3A, &[0xBA][..], 0x1E)
            };
            assert!(feed(&mut state, shift, 0).is_empty());
            feed(&mut state, both_shift_release_left, 0);
            assert_stroke(stroke(&mut state, a, false, 0), Key::Char('A'));
            feed(&mut state, release_right_shift, 0);
            assert_stroke(stroke(&mut state, a, false, 0), Key::Char('a'));
            feed(&mut state, &[caps, caps], 0);
            assert_stroke(stroke(&mut state, a, false, 0), Key::Char('A'));
            feed(&mut state, shift, 0);
            assert_stroke(stroke(&mut state, a, false, 0), Key::Char('a'));
            feed(&mut state, both_shift_release_left, 0);
            feed(&mut state, release_right_shift, 0);
            feed(&mut state, caps_up, 0);
            feed(&mut state, &[caps], 0);
            assert_stroke(stroke(&mut state, a, false, 0), Key::Char('a'));

            let (ctrl, alt, left, right) = if set2 {
                (0x14, 0x11, 0x6B, 0x74)
            } else {
                (0x1D, 0x38, 0x4B, 0x4D)
            };
            feed(&mut state, &[ctrl, 0xE0, ctrl, alt, 0xE0, alt], 0);
            for code in [ctrl, alt] {
                if set2 {
                    feed(&mut state, &[0xF0, code], 0);
                } else {
                    feed(&mut state, &[code | 0x80], 0);
                }
            }
            let events = stroke(&mut state, left, true, 0);
            assert!(events.iter().all(|event| event.modifiers.ctrl && event.modifiers.alt));
            assert_stroke(events, Key::WordLeft);
            assert_stroke(stroke(&mut state, right, true, 0), Key::WordRight);
            for code in [ctrl, alt] {
                if set2 {
                    feed(&mut state, &[0xE0, 0xF0, code], 0);
                } else {
                    feed(&mut state, &[0xE0, code | 0x80], 0);
                }
            }
            assert_eq!(state.modifiers(), input::KeyModifiers::default());
        }
    }

    #[test]
    fn pause_and_print_screen_do_not_change_real_modifiers() {
        let mut set1 = KeyboardState::new();
        assert!(feed(&mut set1, &[0x2A, 0xE0, 0x2A, 0xE0, 0x37, 0xE0, 0xB7, 0xE0, 0xAA], 0).is_empty());
        assert!(feed(&mut set1, &[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5], 0).is_empty());
        assert!(set1.modifiers().shift);
        assert!(!set1.modifiers().ctrl);

        let mut set2 = KeyboardState { scan_set2: true, ..KeyboardState::new() };
        assert!(feed(&mut set2, &[0x12, 0xE0, 0x12, 0xE0, 0x7C, 0xE0, 0xF0, 0x7C, 0xE0, 0xF0, 0x12], 0).is_empty());
        assert!(feed(&mut set2, &[0xE1, 0x14, 0x77, 0xE1, 0xF0, 0x14, 0xF0, 0x77], 0).is_empty());
        assert!(set2.modifiers().shift);
        assert!(!set2.modifiers().ctrl);
    }

    #[test]
    fn backspace_repeats_without_bursts_and_break_wins_at_deadline() {
        for set2 in [false, true] {
            let mut state = KeyboardState { scan_set2: set2, ..KeyboardState::new() };
            let (make, release) = if set2 { (0x66, &[0xF0, 0x66][..]) } else { (0x0E, &[0x8E][..]) };
            let first = feed(&mut state, &[make], 10);
            assert_eq!((first[0].key, first[0].pressed), (Key::Backspace, true));
            assert!(feed(&mut state, &[make], 380).is_empty());
            assert!(state.take_repeat(409).is_none());
            assert_eq!(state.take_repeat(410).unwrap().key, Key::Backspace);
            assert!(state.take_repeat(459).is_none());
            assert_eq!(state.take_repeat(10_000).unwrap().key, Key::Backspace);
            assert!(state.take_repeat(10_000).is_none());

            state.push_scancode(release[0]);
            assert!(state.take_repeat(10_050).is_none());
            let mut end = feed(&mut state, &[], 10_050);
            if set2 {
                assert!(end.is_empty());
                assert!(state.take_repeat(10_050).is_none());
                end = feed(&mut state, &release[1..], 10_050);
            }
            assert_eq!((end[0].key, end[0].pressed), (Key::Backspace, false));
            assert!(state.take_repeat(11_000).is_none());
            assert_stroke(stroke(&mut state, make, false, 11_000), Key::Backspace);
        }
    }

    #[test]
    fn overflow_discards_stale_makes_and_resets_prefixes_and_repeat() {
        let mut state = KeyboardState { scan_set2: true, ..KeyboardState::new() };
        feed(&mut state, &[0x12, 0x66, 0xE0, 0xF0], 0);
        for _ in 0..QUEUE_LEN {
            state.push_scancode(0x12);
        }
        assert_eq!(state.dropped, QUEUE_LEN as u64);
        assert!(state.take_repeat(500).is_none());
        assert_stroke(stroke(&mut state, 0x1C, false, 500), Key::Char('a'));
    }

    #[test]
    fn cancel_make_stops_repeat_and_publishes_modifiers_without_cancelling_on_break() {
        use std::cell::RefCell;
        thread_local! {
            static EVENTS: RefCell<Vec<input::KeyEvent>> = const { RefCell::new(Vec::new()) };
        }
        fn capture(event: &input::InputEvent) {
            if let input::InputEvent::Key(event) = *event {
                EVENTS.with_borrow_mut(|events| events.push(event));
            }
        }
        input::subscribe(capture);
        let mut state = KeyboardState::new();
        for (code, ch) in [(0x2E, '\x03'), (0x2C, '\x1A')] {
            feed(&mut state, &[0x0E, 0xE0, 0x1D], 0);
            let mut cancel = stroke(&mut state, code, false, 500).into_iter();
            assert!(state.take_repeat(501).is_none());
            crate::CANCELLED.set(false);
            assert_eq!(cancel.next().unwrap().publish(), Some(Key::Char(ch)));
            assert!(crate::CANCELLED.get());
            crate::CANCELLED.set(false);
            assert_eq!(cancel.next().unwrap().publish(), None);
            assert!(!crate::CANCELLED.get());
            // An already queued hardware make cannot restart software repeat.
            assert!(feed(&mut state, &[0x0E], 510).is_empty());
            assert!(state.take_repeat(1000).is_none());
            feed(&mut state, &[0x8E], 1010);
        }
        EVENTS.with_borrow(|events| {
            assert_eq!(events.len(), 4);
            for (event, (ch, pressed)) in events.iter().zip([
                ('\x03', true), ('\x03', false), ('\x1A', true), ('\x1A', false),
            ]) {
                assert_eq!(event.key, input::Key::Char(ch));
                assert_eq!(event.pressed, pressed);
                assert!(event.modifiers.ctrl);
            }
        });
    }
}
