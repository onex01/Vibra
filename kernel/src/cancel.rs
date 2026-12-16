//! Cooperative interruption of the synchronous foreground shell command.
//!
//! A request is sticky until the command returns, including during cleanup.
//! It never changes a task's scheduler state or unwinds a stack from an IRQ.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::keyboard::Key;

const PHASE: u64 = 0b11;
const IDLE: u64 = 0;
const RUNNING: u64 = 1;
const REQUESTED: u64 = 2;
// COM1 keys are cheap to read; a fresh keyboard poll can involve USB MMIO.
const SERIAL_BUDGET: usize = 8;
const POLL_INTERVAL_MS: u64 = 10;

pub(crate) struct Foreground(AtomicU64);

// Also used as the kernel's VMM .bss probe.
pub(crate) static FOREGROUND: Foreground = Foreground::new();

impl Foreground {
    const fn new() -> Self {
        Self(AtomicU64::new(IDLE))
    }

    fn begin(&self) -> Option<Scope<'_>> {
        let idle = self.0.load(Relaxed);
        if idle & PHASE != IDLE {
            return None;
        }
        self.0.compare_exchange(idle, idle | RUNNING, Relaxed, Relaxed).ok()?;
        Some(Scope(self))
    }

    fn phase(&self) -> u64 {
        self.0.load(Relaxed) & PHASE
    }

    fn request(&self) -> bool {
        let state = self.0.load(Relaxed);
        match state & PHASE {
            RUNNING => {
                let requested = (state & !PHASE) | REQUESTED;
                // One CAS, no locks, allocations or retry into a new command.
                match self.0.compare_exchange(state, requested, Relaxed, Relaxed) {
                    Ok(_) => true,
                    Err(current) => current == requested,
                }
            }
            REQUESTED => true,
            _ => false,
        }
    }
}

#[must_use = "keep the scope alive until the foreground command has returned"]
pub(crate) struct Scope<'a>(&'a Foreground);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        // Advance the generation in the same transition that clears the flag.
        // A request that observed the old generation cannot change the new one.
        let generation = self.0.0.load(Relaxed) & !PHASE;
        self.0.0.store(generation.wrapping_add(PHASE + 1), Relaxed);
    }
}

fn on_shell_task() -> bool {
    // In the current scheduler, task 0 owns the synchronous shell. Do not let
    // background kernel work inherit the request or consume the shell's input.
    crate::task::current_task_id() == Some(0)
}

/// Open a scope immediately before dispatch, after the prompt has read Enter.
pub(crate) fn begin() -> Option<Scope<'static>> {
    if !on_shell_task() {
        return None;
    }
    FOREGROUND.begin()
}

/// Publish a request. Safe even in IRQ context. Returns false at the prompt.
pub(crate) fn request_cancel() -> bool {
    FOREGROUND.request()
}

/// Check the foreground request from task context without polling input.
pub(crate) fn is_cancelled() -> bool {
    FOREGROUND.phase() == REQUESTED && on_shell_task()
}

/// Use both control characters consistently across all decoded input sources.
pub(crate) fn is_cancel_key(key: Key) -> bool {
    matches!(key, Key::Char('\x03' | '\x1a'))
}

/// Poll only fresh input from a foreground cancellation point. Call in task
/// context, with interrupts enabled and outside locks needed by input/drivers.
/// Ordinary keys go into the existing bounded FIFO; its overflow policy is
/// unchanged. Once cancellation is seen, no further input is consumed here.
pub(crate) fn poll_cancel() -> bool {
    poll_cancel_or_key(|_| false)
}

/// Like `poll_cancel`, with an optional exit key for an interactive command
/// (e.g. top's `q`). The exit key is consumed but does not request global
/// cancellation; all other non-control keys are still deferred.
pub(crate) fn poll_cancel_or_key(mut exit_key: impl FnMut(Key) -> bool) -> bool {
    if FOREGROUND.phase() == IDLE || !on_shell_task() {
        return false;
    }
    if FOREGROUND.phase() == REQUESTED {
        return true;
    }

    // Input subscriptions can call back into code that has a checkpoint.
    // Don't reenter the input drivers from such a callback.
    static POLLING: AtomicBool = AtomicBool::new(false);
    if POLLING.swap(true, Relaxed) {
        return FOREGROUND.phase() == REQUESTED;
    }
    struct PollGuard;
    impl Drop for PollGuard {
        fn drop(&mut self) {
            POLLING.store(false, Relaxed);
        }
    }
    let _polling = PollGuard;

    let mut handle = |key| {
        if is_cancel_key(key) {
            request_cancel();
        } else if exit_key(key) {
            return true;
        } else {
            crate::keyboard::push_back(key);
        }
        FOREGROUND.phase() == REQUESTED
    };

    for _ in 0..SERIAL_BUDGET {
        match crate::serial::poll_key() {
            Some(key) if handle(key) => return true,
            Some(_) => {},
            None => break,
        }
    }
    if FOREGROUND.phase() != REQUESTED {
        if let Some(key) = crate::keyboard::poll_fresh_key() {
            return handle(key);
        }
    }
    FOREGROUND.phase() == REQUESTED
}

/// Wait in the foreground command without putting the shell task to sleep.
/// Returns true on cancellation. Bounded clock-stall fallback (no HLT), and
/// one input checkpoint per short interval, even on input without IRQs.
/// Call with interrupts enabled and no held locks. Use regular timer waits for
/// hardware timing, cleanup, or other operations that must run to completion.
pub(crate) fn sleep_ms(ms: u64) -> bool {
    let mut end = crate::timer::deadline_ms(ms);
    loop {
        if poll_cancel() {
            return true;
        }
        if end.expired() {
            return false;
        }
        let mut next_poll = crate::timer::deadline_ms(ms.min(POLL_INTERVAL_MS));
        while !next_poll.expired() {
            if end.expired() || FOREGROUND.phase() == REQUESTED {
                return poll_cancel();
            }
            core::hint::spin_loop();
        }
    }
}
