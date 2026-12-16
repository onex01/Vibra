//! Bounded cooperative work for a single BSP task-context owner.
//!
//! Drive a locally owned queue at a safe point with IRQs enabled and no spin
//! guards held. Do not publish it to IRQ handlers or other tasks, or hold an
//! external spin lock across `run_pass`. The queue does not mask IRQs, sleep,
//! allocate, spawn tasks or switch contexts. No production caller is wired up.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Save progress in the work item and resume on a later pass.
    Pending,
    /// Finished; the queue will drop the item.
    Complete,
}

pub trait Work {
    /// Run one short, bounded step. Return at a safe point: no held locks or
    /// outstanding DMA that depends on the item's lifetime. A pending item
    /// must be safe to drop if its owner tears down the whole queue. Do not
    /// block on I/O or input or yield to the scheduler here. The queue bounds
    /// calls per pass, not wall time; the work item owns those guarantees.
    fn step(&mut self) -> Step;
}

/// Inline FIFO. Keep the capacity and item size small for the kernel stack.
pub struct WorkQueue<J, const N: usize> {
    items: [Option<J>; N],
    head: usize,
    len: usize,
}

impl<J, const N: usize> WorkQueue<J, N> {
    pub const fn new() -> Self {
        Self {
            items: [const { None }; N],
            head: 0,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// On overflow return the original item, leaving the queue unchanged.
    pub fn try_submit(&mut self, item: J) -> Result<(), J> {
        if self.len == N {
            return Err(item);
        }
        self.push_back(item);
        Ok(())
    }

    fn push_back(&mut self, item: J) {
        debug_assert!(self.len < N);
        let tail = (self.head + self.len) % N;
        debug_assert!(self.items[tail].is_none());
        self.items[tail] = Some(item);
        self.len += 1;
    }
}

impl<J: Work, const N: usize> WorkQueue<J, N> {
    /// Visit at most `max_steps` items in FIFO order, at most once per item
    /// per pass. Pending items go to the tail behind any unvisited items.
    /// Returns the number of steps run. There is no forced cancellation.
    pub fn run_pass(&mut self, max_steps: usize) -> usize {
        let steps = max_steps.min(self.len);
        for _ in 0..steps {
            let mut item = self.items[self.head].take().expect("occupied work slot");
            self.head = (self.head + 1) % N;
            self.len -= 1;
            if item.step() == Step::Pending {
                self.push_back(item);
            }
        }
        steps
    }
}
