//! Read-only task sample types and allocation-free copying helpers.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

/// Состояние задачи (stored scheduler state, not inferred from its name).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TaskState {
    Ready,
    Running,
    Sleeping,
    Zombie,
    Blocked,
}

impl TaskState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskState::Ready => "Ready",
            TaskState::Running => "Running",
            TaskState::Sleeping => "Sleep",
            TaskState::Zombie => "Zombie",
            TaskState::Blocked => "Block",
        }
    }
}

/// Stored priority; the current round-robin scheduler does not weight it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskSnapshot {
    pub id: u32,
    pub name: String,
    pub state: TaskState,
    pub priority: Priority,
    /// Existing scheduler counter; not a duration or a context-switch count.
    pub time_slices: u64,
    /// Scheduler ticks, not nanoseconds.
    pub wake_time: Option<u64>,
    /// Existing CPU accounting plus the uncommitted current interval, excluding
    /// accumulated idle time. A zero last-start marker has no current interval.
    pub cpu_ns: u64,
    /// Whether the scheduler's current index refers to this entry. Kept separate
    /// from state: a sleeping/zombie current entry is reported without rewriting it.
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SchedulerSnapshot {
    pub initialized: bool,
    pub sampled_at_ns: u64,
    pub idle_ns: u64,
    pub tick_count: u64,
    pub switches: u64,
    pub current_task_id: Option<u32>,
    /// All actual TCBs in scheduler order, including zombies. No synthetic rows,
    /// memory usage, per-core statistics or unsupported process metadata.
    pub tasks: Vec<TaskSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    Busy,
    CapacityChanged,
    AllocationFailed,
}

pub(super) fn sample_cpu_ns(
    cpu_ns: u64,
    last_start_ns: u64,
    last_idle_ns: u64,
    is_current: bool,
    now_ns: u64,
    idle_ns: u64,
) -> u64 {
    if !is_current || last_start_ns == 0 {
        return cpu_ns;
    }
    let wall = now_ns.saturating_sub(last_start_ns);
    let idle = idle_ns.saturating_sub(last_idle_ns);
    cpu_ns.saturating_add(wall.saturating_sub(idle))
}

/// Storage allocated before taking SCHEDULER. `push` never grows a buffer.
pub(super) struct SnapshotBuffer {
    entries: Vec<(TaskSnapshot, Range<usize>)>,
    names: String,
}

impl SnapshotBuffer {
    pub(super) fn new(count: usize, name_bytes: usize) -> Result<Self, SnapshotError> {
        let mut entries = Vec::new();
        let mut names = String::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| SnapshotError::AllocationFailed)?;
        names
            .try_reserve_exact(name_bytes)
            .map_err(|_| SnapshotError::AllocationFailed)?;
        Ok(Self { entries, names })
    }

    pub(super) fn push(&mut self, row: TaskSnapshot, name: &str) -> Result<(), SnapshotError> {
        if self.entries.len() == self.entries.capacity()
            || name.len() > self.names.capacity() - self.names.len()
        {
            return Err(SnapshotError::CapacityChanged);
        }
        let start = self.names.len();
        self.names.push_str(name);
        self.entries.push((row, start..self.names.len()));
        Ok(())
    }

    /// Build individually owned names after releasing the scheduler lock.
    pub(super) fn finish(self) -> Result<Vec<TaskSnapshot>, SnapshotError> {
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.entries.len())
            .map_err(|_| SnapshotError::AllocationFailed)?;
        for (mut row, range) in self.entries {
            let name = &self.names[range];
            row.name
                .try_reserve_exact(name.len())
                .map_err(|_| SnapshotError::AllocationFailed)?;
            row.name.push_str(name);
            rows.push(row);
        }
        Ok(rows)
    }
}
