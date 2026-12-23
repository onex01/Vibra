//! Exercise the real scheduler API without executing privileged instructions.
#![allow(dead_code)]

extern crate alloc;
pub use std::println;

#[path = "../../../kernel/src/task/mod.rs"]
mod task;

mod interrupts {
    use std::cell::Cell;

    thread_local! {
        pub static ENABLED: Cell<bool> = const { Cell::new(true) };
        pub static AFTER_INSPECTION: Cell<Option<fn()>> = const { Cell::new(None) };
    }

    pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
        let was_enabled = ENABLED.replace(false);
        let result = f();
        ENABLED.set(was_enabled);
        if was_enabled {
            if let Some(hook) = AFTER_INSPECTION.take() {
                hook();
            }
        }
        result
    }

    pub mod idt {
        pub static TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    }
    pub mod apic {
        pub fn is_active() -> bool {
            false
        }
        pub fn eoi() {}
    }
    pub mod pic {
        pub unsafe fn eoi(_: u8) {}
    }
}

mod timer {
    use std::cell::Cell;

    thread_local! {
        pub static NOW: Cell<u64> = const { Cell::new(0) };
        pub static IDLE: Cell<u64> = const { Cell::new(0) };
        pub static CHECK_LOCK: Cell<bool> = const { Cell::new(false) };
    }

    pub fn uptime_ns() -> u64 {
        if CHECK_LOCK.replace(false) {
            assert!(!crate::interrupts::ENABLED.get());
            assert_eq!(
                crate::task::snapshot(),
                Err(crate::task::SnapshotError::Busy)
            );
            assert!(!crate::interrupts::ENABLED.get());
        }
        NOW.get()
    }
    pub fn idle_ns() -> u64 {
        IDLE.get()
    }
    pub fn idle_wait() {
        unreachable!()
    }
}

mod serial {
    pub fn debugcon_println(_: core::fmt::Arguments<'_>) {}
}
mod gdt {
    pub fn set_kernel_stack(_: u64) {}
}
mod syscall {
    pub fn update_kernel_stack(_: u64) {}
    pub fn save_user_rsp(_: u64) {}
    pub fn save_user_rflags(_: u64) {}
}
mod memory {
    pub mod pmm {
        pub fn alloc_frame() -> Option<usize> {
            unreachable!()
        }
        pub fn alloc_frame_zeroed(_: u64) -> Option<u64> {
            unreachable!()
        }
    }
    pub mod vmm {
        pub fn map_user_page_fresh(_: u64, _: bool, _: bool) -> Option<u64> {
            unreachable!()
        }
    }
    pub mod paging {
        pub static HHDM_OFFSET: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
    }
}

#[test]
fn snapshot_reports_existing_tasks_and_survives_scheduler_changes() {
    use task::{Priority, SnapshotError, TaskState};

    let empty = task::snapshot().unwrap();
    assert!(!empty.initialized);
    assert!(empty.tasks.is_empty());
    assert_eq!(empty.current_task_id, None);

    task::init();
    // Spawn after sizing. A partial snapshot of the newly enlarged table
    // must not escape, and the caller must be able to try again.
    interrupts::AFTER_INSPECTION.set(Some(|| {
        assert_eq!(
            task::spawn("рабочая 🦀", || {}, Priority::Critical),
            Some(2)
        );
    }));
    assert_eq!(task::snapshot(), Err(SnapshotError::CapacityChanged));

    task::note_tick();
    task::sleep_task(2, 7);
    timer::NOW.set(10);
    let first = task::snapshot().unwrap();
    assert!(first.initialized);
    assert_eq!(
        (first.tick_count, first.switches, first.tasks.len()),
        (1, 0, 3)
    );
    assert_eq!(first.current_task_id, Some(0));
    assert!(first.tasks[0].is_current);
    assert_eq!(first.tasks[0].cpu_ns, 0); // boot has no last-start marker
    assert_eq!(first.tasks[2].id, 2);
    assert_eq!(first.tasks[2].name, "рабочая 🦀");
    assert_eq!(first.tasks[2].state, TaskState::Sleeping);
    assert_eq!(first.tasks[2].priority, Priority::Critical);
    assert_eq!(first.tasks[2].wake_time, Some(8));

    // Run scheduling handlers as ordinary functions; never switch host stacks.
    interrupts::without_interrupts(|| task::softirq_handler(0));
    timer::NOW.set(50);
    timer::IDLE.set(25);
    task::exit_task(2);
    timer::CHECK_LOCK.set(true);
    let second = task::snapshot().unwrap();
    assert!(interrupts::ENABLED.get());
    assert_eq!(
        (second.sampled_at_ns, second.idle_ns, second.switches),
        (50, 25, 1)
    );
    assert_eq!(second.current_task_id, Some(1));
    assert_eq!(second.tasks[0].state, TaskState::Ready);
    assert!(second.tasks[1].is_current);
    assert_eq!(second.tasks[1].cpu_ns, 15);
    assert_eq!(second.tasks[2].state, TaskState::Zombie);
    assert_eq!(first.tasks[2].state, TaskState::Sleeping);

    // A snapshot must not commit the live interval into scheduler accounting.
    interrupts::without_interrupts(|| {
        for _ in 0..3 {
            task::tick_and_switch(0);
        }
        assert!(!interrupts::ENABLED.get());
        let third = task::snapshot().unwrap();
        assert!(!interrupts::ENABLED.get());
        assert_eq!(third.current_task_id, Some(0));
        assert_eq!(third.tasks[1].cpu_ns, 15);
        assert_eq!(third.tasks[1].time_slices, 1);
    });
    assert!(interrupts::ENABLED.get());
}
