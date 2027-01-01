//! Host harness for the production xHCI, EHCI and BOT drivers.
#![allow(dead_code)]
extern crate alloc;
pub use std::println;

#[path = "../kernel/src/timer/deadline.rs"]
mod deadline;

mod timer {
    use super::deadline;
    use std::cell::{Cell, RefCell};

    type EventHook = Option<(u64, Box<dyn FnOnce()>)>;
    thread_local! {
        static TIME_MS: Cell<u64> = const { Cell::new(0) };
        static TICKING: Cell<bool> = const { Cell::new(false) };
        static EVENT_HOOK: RefCell<EventHook> = const { RefCell::new(None) };
    }

    // Default: selected PIT with interrupts masked. Individual tests can
    // drive time deterministically and inject an event on a chosen tick.
    pub(super) fn source_hz() -> u64 { 100 }
    pub(super) fn sleep_ms(_: u64) {}
    pub(super) fn now_ns() -> u64 { TIME_MS.get() * 1_000_000 }

    pub(super) fn with_ticking_clock(event_ms: u64, hook: impl FnOnce() + 'static, test: impl FnOnce()) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TICKING.set(false);
                TIME_MS.set(0);
                EVENT_HOOK.with(|hook| { hook.borrow_mut().take(); });
            }
        }
        EVENT_HOOK.with(|state| *state.borrow_mut() = Some((event_ms, Box::new(hook))));
        TICKING.set(true);
        let _reset = Reset;
        test();
    }

    pub(super) struct Deadline(deadline::Deadline);
    pub(super) fn deadline_ms(ms: u64) -> Deadline { Deadline(deadline::Deadline::new(TIME_MS.get(), ms, 512)) }
    impl Deadline {
        pub(super) fn expired(&mut self) -> bool {
            if TICKING.get() {
                let now = TIME_MS.get() + 1;
                TIME_MS.set(now);
                EVENT_HOOK.with(|state| {
                    let mut state = state.borrow_mut();
                    if state.as_ref().is_some_and(|(at, _)| *at == now) {
                        let (_, hook) = state.take().unwrap();
                        hook();
                    }
                });
            }
            self.0.expired_at(TIME_MS.get())
        }
    }
}

mod memory {
    pub mod dma {
        use std::cell::Cell;

        thread_local! { pub static DROPS: Cell<usize> = const { Cell::new(0) }; }
        thread_local! { pub static PHYSICAL_OVERRIDE: Cell<Option<usize>> = const { Cell::new(None) }; }

        #[derive(Clone, Copy)]
        #[repr(C, align(64))]
        struct AlignedBlock([u8; 64]);

        pub struct DmaBuffer(Box<[AlignedBlock]>, usize, usize);
        impl DmaBuffer {
            pub fn allocate(size: usize) -> Option<Self> {
                let rounded = size.div_ceil(4096) * 4096;
                let blocks: Box<[AlignedBlock]> = vec![AlignedBlock([0; 64]); rounded / 64].into();
                let phys = PHYSICAL_OVERRIDE.get().unwrap_or(blocks.as_ptr() as usize);
                Some(Self(blocks, size, phys))
            }
            pub fn physical_address(&self) -> usize { self.2 }
            pub fn allocated_len(&self) -> usize { self.0.len() * 64 }
            pub fn as_ptr(&self) -> *const u8 { self.0.as_ptr().cast() }
            pub fn as_mut_ptr(&mut self) -> *mut u8 { self.0.as_mut_ptr().cast() }
            pub fn as_slice(&self) -> &[u8] {
                unsafe { std::slice::from_raw_parts(self.as_ptr(), self.1) }
            }
            pub fn as_mut_slice(&mut self) -> &mut [u8] {
                unsafe { std::slice::from_raw_parts_mut(self.as_mut_ptr(), self.1) }
            }
            pub fn len(&self) -> usize { self.1 }
        }
        impl Drop for DmaBuffer {
            fn drop(&mut self) { DROPS.with(|n| n.set(n.get() + 1)); }
        }
    }
}

#[path = "usb_host.rs"]
mod drivers;

#[path = "usb_host/shared_disk.rs"]
mod fs;

#[test]
fn intel_routing_uses_available_masks_and_superspeed_before_usb2() {
    drivers::pci::set_config(&[(0xd0, 0), (0xd4, 0x0003_07ff), (0xd8, 0), (0xdc, 0x3f)]);
    assert_eq!(drivers::usb::xhci::enable_intel_port_routing(0, 0x14, 0),
        Some((0, 0x0003_07ff, 0, 0x3f)));
    assert_eq!(drivers::pci::writes(), vec![(0xd8, 0x3f), (0xd0, 0x0003_07ff)]);
}

#[test]
fn intel_routing_missing_or_unreadable_masks_never_write() {
    for masks in [(0, 0), (u32::MAX, 0xf), (0x7ff, u32::MAX), (u32::MAX, u32::MAX)] {
        drivers::pci::set_config(&[(0xd4, masks.0), (0xdc, masks.1)]);
        assert_eq!(drivers::usb::xhci::enable_intel_port_routing(0, 0x14, 0), None);
        assert!(drivers::pci::writes().is_empty());
    }
}

#[test]
fn intel_routing_keeps_usb2_only_and_usb3_only_masks() {
    for masks in [(0x7ff, 0), (0, 0x1f)] {
        drivers::pci::set_config(&[(0xd4, masks.0), (0xdc, masks.1)]);
        assert_eq!(drivers::usb::xhci::enable_intel_port_routing(0, 0x14, 0),
            Some((0, masks.0, 0, masks.1)));
        assert_eq!(drivers::pci::writes(), vec![(0xd8, masks.1), (0xd0, masks.0)]);
    }
}
