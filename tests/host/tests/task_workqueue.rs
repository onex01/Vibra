#[path = "../../../kernel/src/task/workqueue.rs"]
mod workqueue;

use std::cell::{Cell, RefCell};
use workqueue::{Step, Work, WorkQueue};

#[derive(Debug)]
struct Job<'a> {
    id: u8,
    remaining: usize,
    trace: &'a RefCell<Vec<u8>>,
}

impl Work for Job<'_> {
    fn step(&mut self) -> Step {
        self.trace.borrow_mut().push(self.id);
        self.remaining -= 1;
        if self.remaining == 0 {
            Step::Complete
        } else {
            Step::Pending
        }
    }
}

#[test]
fn budget_rotates_pending_work_behind_unvisited_items() {
    let trace = RefCell::new(Vec::new());
    let mut queue = WorkQueue::<_, 3>::new();
    for (id, remaining) in [(1, 3), (2, 1), (3, 2)] {
        queue
            .try_submit(Job {
                id,
                remaining,
                trace: &trace,
            })
            .unwrap();
    }

    assert_eq!(queue.run_pass(0), 0);
    assert!(trace.borrow().is_empty());
    assert_eq!(queue.len(), 3);
    assert_eq!(queue.run_pass(2), 2);
    assert_eq!(*trace.borrow(), [1, 2]);
    assert_eq!(queue.len(), 2);

    queue
        .try_submit(Job {
            id: 4,
            remaining: 1,
            trace: &trace,
        })
        .unwrap();
    assert_eq!(queue.run_pass(usize::MAX), 3);
    assert_eq!(*trace.borrow(), [1, 2, 3, 1, 4]);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue.run_pass(3), 2);
    assert_eq!(*trace.borrow(), [1, 2, 3, 1, 4, 3, 1]);
    assert!(queue.is_empty());
    assert_eq!(queue.run_pass(usize::MAX), 0);
}

#[test]
fn single_slot_runs_pending_item_once_even_with_excess_budget() {
    let trace = RefCell::new(Vec::new());
    let mut queue = WorkQueue::<_, 1>::new();
    queue
        .try_submit(Job {
            id: 1,
            remaining: 2,
            trace: &trace,
        })
        .unwrap();

    assert_eq!(queue.run_pass(usize::MAX), 1);
    assert_eq!(queue.len(), 1);
    assert_eq!(*trace.borrow(), [1]);
    assert_eq!(queue.run_pass(usize::MAX), 1);
    assert!(queue.is_empty());
    assert_eq!(*trace.borrow(), [1, 1]);
}

#[derive(Debug)]
struct Tracked<'a> {
    drops: &'a Cell<usize>,
    outcome: Step,
}

impl Work for Tracked<'_> {
    fn step(&mut self) -> Step {
        self.outcome
    }
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

#[test]
fn full_queue_returns_ownership_and_drops_only_at_completion_or_teardown() {
    let completed = Cell::new(0);
    let pending = Cell::new(0);
    let rejected = Cell::new(0);
    let mut queue = WorkQueue::<_, 2>::new();
    queue
        .try_submit(Tracked {
            drops: &completed,
            outcome: Step::Complete,
        })
        .unwrap();
    queue
        .try_submit(Tracked {
            drops: &pending,
            outcome: Step::Pending,
        })
        .unwrap();
    let item = queue
        .try_submit(Tracked {
            drops: &rejected,
            outcome: Step::Complete,
        })
        .unwrap_err();
    assert_eq!((completed.get(), pending.get(), rejected.get()), (0, 0, 0));
    assert_eq!(queue.len(), 2);

    assert_eq!(queue.run_pass(2), 2);
    assert_eq!((completed.get(), pending.get(), rejected.get()), (1, 0, 0));
    queue.try_submit(item).unwrap();
    assert_eq!(queue.run_pass(2), 2);
    assert_eq!((completed.get(), pending.get(), rejected.get()), (1, 0, 1));
    drop(queue);
    assert_eq!((completed.get(), pending.get(), rejected.get()), (1, 1, 1));
}

#[test]
fn zero_capacity_rejects_submissions_and_runs_no_steps() {
    let trace = RefCell::new(Vec::new());
    let mut queue = WorkQueue::<_, 0>::new();
    let item = queue
        .try_submit(Job {
            id: 7,
            remaining: 1,
            trace: &trace,
        })
        .unwrap_err();
    assert_eq!(item.id, 7);
    assert!(queue.is_empty());
    assert_eq!(queue.run_pass(usize::MAX), 0);
    assert!(trace.borrow().is_empty());
}
