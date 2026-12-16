//! Run with `bash .ci/run bash scripts/host-test.sh --test shell_cancel`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

#[path = "../../../kernel/src/cancel.rs"]
mod cancel;

#[path = "../../../kernel/src/timer/deadline.rs"]
mod deadline;

use keyboard::Key;

#[derive(Default)]
struct Input {
    serial: VecDeque<Key>,
    keyboard: VecDeque<Key>,
    deferred: Vec<Key>,
    hardware_polls: usize,
    ctrl_delivered_on_poll: Option<usize>,
}

thread_local! {
    static INPUT: RefCell<Input> = RefCell::new(Input::default());
    static TASK: Cell<u32> = const { Cell::new(0) };
    static CLOCK_NS: Cell<u64> = const { Cell::new(0) };
    static CLOCK_STEP_NS: Cell<u64> = const { Cell::new(0) };
}

mod task {
    pub fn current_task_id() -> Option<u32> {
        Some(super::TASK.get())
    }
}

mod serial {
    pub fn poll_key() -> Option<super::Key> {
        super::INPUT.with_borrow_mut(|i| i.serial.pop_front())
    }
}

mod keyboard {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Key {
        Char(char),
        Enter,
    }

    pub fn poll_fresh_key() -> Option<Key> {
        super::INPUT.with_borrow_mut(|i| {
            i.hardware_polls += 1;
            if i.ctrl_delivered_on_poll == Some(i.hardware_polls) {
                return Some(Key::Char('\x1a'));
            }
            i.keyboard.pop_front()
        })
    }

    pub fn push_back(key: Key) {
        super::INPUT.with_borrow_mut(|i| {
            if i.deferred.len() < 64 {
                i.deferred.push(key);
            }
        });
    }
}

mod timer {
    use super::{deadline::Deadline, CLOCK_NS, CLOCK_STEP_NS};

    fn now() -> u64 {
        let old = CLOCK_NS.get();
        CLOCK_NS.set(old + CLOCK_STEP_NS.get());
        old
    }

    impl Deadline {
        pub fn expired(&mut self) -> bool {
            self.expired_at(now())
        }
    }

    pub fn deadline_ms(ms: u64) -> Deadline {
        Deadline::new(now(), ms.saturating_mul(1_000_000), 128)
    }
}

#[test]
fn ctrl_requests_are_scoped_to_the_foreground_command() {
    let c = Key::Char('\x03');
    let z = Key::Char('\x1a');

    // Ctrl+C at the prompt is handled by the line editor, not the next command.
    assert!(!cancel::request_cancel());
    assert!(!cancel::poll_cancel());
    {
        let _command = cancel::begin().unwrap();
        assert!(cancel::begin().is_none());
        assert!(!cancel::is_cancelled());
        INPUT.with_borrow_mut(|i| {
            i.deferred.push(Key::Char('a'));
            i.serial.extend([Key::Char('b'), c, Key::Enter]);
            i.keyboard.push_back(Key::Char('k'));
        });

        TASK.set(23);
        assert!(!cancel::poll_cancel(), "background task cannot consume shell input");
        TASK.set(0);
        assert!(cancel::poll_cancel(), "recognize Ctrl+C behind ordinary input");
        assert!(cancel::is_cancelled());
        assert!(cancel::request_cancel(), "repeated requests remain sticky");
        assert!(cancel::poll_cancel(), "cleanup still sees the same request");
        TASK.set(23);
        assert!(!cancel::poll_cancel());
        assert!(!cancel::is_cancelled());
        TASK.set(0);
        INPUT.with_borrow(|i| {
            assert_eq!(i.deferred, [Key::Char('a'), Key::Char('b')]);
            assert_eq!(i.serial, [Key::Enter]);
            assert_eq!(i.keyboard, [Key::Char('k')]);
            assert_eq!(i.hardware_polls, 0);
        });
    }
    assert!(!cancel::is_cancelled());
    {
        let _next_command = cancel::begin().unwrap();
        assert!(!cancel::poll_cancel(), "old request must not affect next command");
        INPUT.with_borrow(|i| {
            assert_eq!(i.deferred, [Key::Char('a'), Key::Char('b'), Key::Enter, Key::Char('k')]);
        });
        INPUT.with_borrow_mut(|i| {
            i.deferred.resize(64, Key::Char('a'));
            // Even continuous COM1 traffic must not starve the keyboard, and a
            // full typeahead queue must not hide Ctrl+Z from the foreground.
            i.serial.resize(128, Key::Char('b'));
            i.keyboard.push_back(z);
        });
        assert!(cancel::poll_cancel());
        INPUT.with_borrow(|i| {
            assert_eq!(i.deferred.len(), 64);
            assert!(!i.serial.is_empty());
            assert!(i.keyboard.is_empty());
        });
    }

    INPUT.set(Input::default());
    {
        let _monitor = cancel::begin().unwrap();
        INPUT.with_borrow_mut(|i| i.keyboard.push_back(Key::Char('q')));
        assert!(cancel::poll_cancel_or_key(|key| key == Key::Char('q')));
        assert!(!cancel::is_cancelled());
        INPUT.with_borrow(|i| assert!(i.deferred.is_empty()));
    }

    // A long wait must poll after entering the wait; an entry-only checkpoint
    // would miss Ctrl+Z and run the full minute. Never sleep the scheduler task.
    INPUT.set(Input::default());
    CLOCK_STEP_NS.set(500_000);
    {
        let _waiting = cancel::begin().unwrap();
        INPUT.with_borrow_mut(|i| i.ctrl_delivered_on_poll = Some(2));
        let start = CLOCK_NS.get();
        assert!(cancel::sleep_ms(60_000));
        assert!(CLOCK_NS.get() - start < 100_000_000);
        assert!(cancel::is_cancelled());
    }

    assert!(!cancel::request_cancel());
    INPUT.set(Input::default());
    {
        let _waiting = cancel::begin().unwrap();
        let start = CLOCK_NS.get();
        assert!(!cancel::sleep_ms(20));
        assert!(CLOCK_NS.get() - start >= 20_000_000);
        CLOCK_STEP_NS.set(0);
        // Still returns with the shell runnable if the clock stops.
        assert!(!cancel::sleep_ms(60_000));
    }
}
