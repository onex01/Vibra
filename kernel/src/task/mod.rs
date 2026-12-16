// Preemptive Task Scheduler — round-robin с контекстным переключением.
//
// Каждая задача имеет kernel stack (8KB, heap-allocated) + TCB.
// Timer (vector 32) → naked stub → tick_and_switch(ctx) -> new_rsp.
// Yield → INT 0x81 → softirq_naked_stub → softirq_handler(ctx) -> new_rsp.
// Формат контекста — единый: 15 GP + iretq frame (5 слов) = 160 байт.

pub mod ctx_switch;
pub mod user;
pub mod workqueue;
mod policy;

pub use policy::{Priority, SchedulerSnapshot, SnapshotError, TaskSnapshot, TaskState};

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use core::sync::atomic::{AtomicBool, Ordering};
use core::alloc::Layout;

const KERNEL_STACK_SIZE: usize = 8 * 1024; // 8 KiB

/// Выделить kernel stack через alloc_zeroed (без large temp на стеке).
/// Возвращает (ptr, top_addr).
fn alloc_kstack() -> Option<(*mut u8, u64)> {
    let layout = Layout::from_size_align(KERNEL_STACK_SIZE, 16).ok()?;
    unsafe {
        let ptr = alloc::alloc::alloc_zeroed(layout);
        if ptr.is_null() {
            None
        } else {
            let top = ptr as u64 + KERNEL_STACK_SIZE as u64;
            Some((ptr, top))
        }
    }
}

/// Task Control Block
pub struct Task {
    pub id: u32,
    pub name: String,
    pub state: TaskState,
    pub priority: Priority,
    pub time_slices: u64,
    pub wake_time: Option<u64>,
    pub entry: Option<fn()>,
    /// Указатель на сохранённый контекст (rsp)
    saved_rsp: u64,
    /// Kernel stack pointer + layout для dealloc
    kstack_ptr: *mut u8,
    kstack_layout: Layout,
    /// Верхушка kernel stack (для TSS.rsp0 при ring3→ring0 переходе)
    kstack_top: Option<u64>,
    /// User RSP и RFLAGS для syscall_entry (сохраняются при context switch)
    user_rsp: u64,
    user_rflags: u64,
    /// Сколько наносекунд задача реально занимала CPU.
    pub cpu_ns: u64,
    /// Когда задача последний раз получала CPU (`timer::uptime_ns`).
    last_start_ns: u64,
    /// Значение `timer::idle_ns()` на момент последнего входа в задачу.
    /// Нужно, чтобы не засчитывать `hlt` как CPU-время задачи.
    last_idle_ns: u64,
}

// SAFETY: kernel stack pointer used only by scheduler, single-threaded kernel
unsafe impl Send for Task {}
unsafe impl Sync for Task {}

impl Drop for Task {
    fn drop(&mut self) {
        if !self.kstack_ptr.is_null() {
            unsafe { alloc::alloc::dealloc(self.kstack_ptr, self.kstack_layout); }
        }
    }
}

/// Планировщик
pub struct Scheduler {
    tasks: Vec<Task>,
    current: Option<usize>,
    tick_count: u64,
    quantum: u64,
    next_id: u32,
    switches: u64,
}

static SCHEDULER: Mutex<Option<Scheduler>> = Mutex::new(None);
static SCHED_READY: AtomicBool = AtomicBool::new(false);

/// Продвинуть счётчик планировщика и разбудить задачи, чьё время пришло.
fn advance_tick(sched: &mut Scheduler) {
    sched.tick_count += 1;

    // Диагностика: тик-маркер идёт напрямую на debugcon, поэтому виден даже
    // если shell перестал получать управление.
    if sched.tick_count % 500 == 0 {
        crate::serial::debugcon_println(format_args!("[TICK] {}", sched.tick_count));
    }

    // Пробуждаем спящие
    let tc = sched.tasks.len();
    for i in 0..tc {
        if sched.tasks[i].state == TaskState::Sleeping {
            if let Some(wt) = sched.tasks[i].wake_time {
                if sched.tick_count >= wt {
                    sched.tasks[i].state = TaskState::Ready;
                    sched.tasks[i].wake_time = None;
                }
            }
        }
    }
}

/// Тик без переключения контекста.
///
/// Используется обработчиком LAPIC timer (vector 48), когда PIC IRQ0
/// не доставляется. `try_lock` гарантирует, что прерывание не зависнет
/// на локе планировщика, который держит прерванный код.
pub fn note_tick() {
    crate::interrupts::idt::TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if let Some(mut guard) = SCHEDULER.try_lock() {
        if let Some(ref mut sched) = *guard {
            advance_tick(sched);
        }
    }
}


/// ===== Вызывается из naked stub =====

/// Обработчик тика: вызывается из timer_naked_stub.
/// Возвращает old_rsp (если контекст не меняется) или new_rsp.
#[no_mangle]
pub extern "sysv64" fn tick_and_switch(ctx_ptr: u64) -> u64 {
    // EOI обязателен ДО любой попытки взять SCHEDULER: если лок занят и мы
    // вернёмся раньше, PIC не получит EOI и таймер замолчит навсегда
    // (shell навсегда останется в hlt, heartbeat исчезает).
    if crate::interrupts::apic::is_active() {
        crate::interrupts::apic::eoi();
    } else {
        unsafe { crate::interrupts::pic::eoi(0); }
    }

    // Время идёт независимо от того, взяли ли мы лок планировщика.
    crate::interrupts::idt::TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    let mut guard = match SCHEDULER.try_lock() {
        Some(g) => g,
        None => return ctx_ptr,
    };
    let sched = match *guard {
        Some(ref mut s) => s,
        None => return ctx_ptr,
    };

    advance_tick(sched);

    // Квант
    let tc = sched.tasks.len();
    if sched.tick_count % sched.quantum != 0 || tc <= 1 {
        return ctx_ptr;
    }

    let cur = match sched.current {
        Some(i) => i,
        None => return ctx_ptr,
    };

    sched.tasks[cur].saved_rsp = ctx_ptr;
    // Per-task CPU time: сколько задача реально держала CPU между тиками.
    let now_ns = crate::timer::uptime_ns();
    let idle_now = crate::timer::idle_ns();
    if sched.tasks[cur].last_start_ns != 0 {
        let wall = now_ns.saturating_sub(sched.tasks[cur].last_start_ns);
        let idle = idle_now.saturating_sub(sched.tasks[cur].last_idle_ns);
        sched.tasks[cur].cpu_ns = sched.tasks[cur]
            .cpu_ns
            .saturating_add(wall.saturating_sub(idle));
    }
    // Zombie не воскрешаем: задача, завершившаяся в обработчике (например,
    // page fault в ring 3), не должна снова стать Ready на следующем тике.
    if sched.tasks[cur].state == TaskState::Running {
        sched.tasks[cur].state = TaskState::Ready;
    }
    sched.tasks[cur].time_slices += 1;

    // Round-robin
    let mut next = (cur + 1) % tc;
    let start = next;
    loop {
        if sched.tasks[next].state == TaskState::Ready {
            break;
        }
        next = (next + 1) % tc;
        if next == start {
            sched.tasks[cur].state = TaskState::Running;
            sched.current = Some(cur);
            return ctx_ptr;
        }
    }

    sched.tasks[next].state = TaskState::Running;
    sched.tasks[next].last_start_ns = now_ns;
    sched.tasks[next].last_idle_ns = idle_now;
    sched.current = Some(next);
    sched.switches += 1;

    // Обновляем TSS.rsp0 и kernel stack
    if let Some(kstack_top) = sched.tasks[next].kstack_top {
        crate::gdt::set_kernel_stack(kstack_top);
        crate::syscall::update_kernel_stack(kstack_top);
    }

    // Сохраняем user RSP и RFLAGS из TCB (не читаем из памяти — избегаем page fault)
    let user_rsp = sched.tasks[next].user_rsp;
    let user_rflags = sched.tasks[next].user_rflags;
    crate::syscall::save_user_rsp(user_rsp);
    crate::syscall::save_user_rflags(user_rflags);

    sched.tasks[next].saved_rsp
}

/// Soft IRQ handler (yield)
#[no_mangle]
pub extern "sysv64" fn softirq_handler(ctx_ptr: u64) -> u64 {
    let mut guard = match SCHEDULER.try_lock() {
        Some(g) => g,
        None => return ctx_ptr,
    };
    let sched = match *guard {
        Some(ref mut s) => s,
        None => return ctx_ptr,
    };

    let cur = match sched.current {
        Some(i) => i,
        None => return ctx_ptr,
    };
    let tc = sched.tasks.len();
    if tc <= 1 {
        return ctx_ptr;
    }

    sched.tasks[cur].saved_rsp = ctx_ptr;
    let now_ns = crate::timer::uptime_ns();
    let idle_now = crate::timer::idle_ns();
    if sched.tasks[cur].last_start_ns != 0 {
        let wall = now_ns.saturating_sub(sched.tasks[cur].last_start_ns);
        let idle = idle_now.saturating_sub(sched.tasks[cur].last_idle_ns);
        sched.tasks[cur].cpu_ns = sched.tasks[cur]
            .cpu_ns
            .saturating_add(wall.saturating_sub(idle));
    }
    if sched.tasks[cur].state == TaskState::Running {
        sched.tasks[cur].state = TaskState::Ready;
    }

    let mut next = (cur + 1) % tc;
    let start = next;
    loop {
        if sched.tasks[next].state == TaskState::Ready {
            break;
        }
        next = (next + 1) % tc;
        if next == start {
            sched.tasks[cur].state = TaskState::Running;
            return ctx_ptr;
        }
    }

    sched.tasks[next].state = TaskState::Running;
    sched.tasks[next].last_start_ns = now_ns;
    sched.tasks[next].last_idle_ns = idle_now;
    sched.current = Some(next);
    sched.switches += 1;

    if let Some(kstack_top) = sched.tasks[next].kstack_top {
        crate::gdt::set_kernel_stack(kstack_top);
    }

    sched.tasks[next].saved_rsp
}

/// ===== API =====

pub fn init() {
    let layout = match Layout::from_size_align(KERNEL_STACK_SIZE, 16) {
        Ok(l) => l,
        Err(_) => { crate::println!("[SCHED] FATAL: bad layout"); return; }
    };

    // kstack0 не используется для kshell (текущий поток на Limine стеке),
    // но TCB требует поле — выделяем最小 стек, он не будет переключаться.
    let (ptr0, top0) = match alloc_kstack() {
        Some(v) => v,
        None => { crate::println!("[SCHED] FATAL: no memory for kstack0"); return; }
    };

    let mut scheduler = Scheduler {
        tasks: Vec::new(),
        current: None,
        tick_count: 0,
        quantum: 4,
        next_id: 0,
        switches: 0,
    };

    // Задача 0 = kshell (текущий поток, Limine stack)
    scheduler.tasks.push(Task {
        id: 0,
        name: String::from("kshell"),
        state: TaskState::Running,
        priority: Priority::High,
        time_slices: 0,
        wake_time: None,
        entry: None,
        saved_rsp: 0,
        kstack_ptr: ptr0,
        kstack_layout: layout,
        kstack_top: Some(top0),
        user_rsp: 0,
        user_rflags: 0x200,
        cpu_ns: 0,
        last_start_ns: 0,
        last_idle_ns: 0,
    });
    scheduler.current = Some(0);

    // Задача 1 = idle
    let (ptr1, top1) = match alloc_kstack() {
        Some(v) => v,
        None => { crate::println!("[SCHED] FATAL: no memory for kstack1"); return; }
    };
    let rsp1 = unsafe { ctx_switch::prepare_task_stack(top1, idle_task_entry as u64) };

    scheduler.tasks.push(Task {
        id: 1,
        name: String::from("idle"),
        state: TaskState::Ready,
        priority: Priority::Low,
        time_slices: 0,
        wake_time: None,
        entry: Some(idle_task_entry as fn()),
        saved_rsp: rsp1,
        kstack_ptr: ptr1,
        kstack_layout: layout,
        kstack_top: Some(top1),
        user_rsp: 0,
        user_rflags: 0x200,
        cpu_ns: 0,
        last_start_ns: 0,
        last_idle_ns: 0,
    });

    scheduler.next_id = 2;
    *SCHEDULER.lock() = Some(scheduler);
    SCHED_READY.store(true, Ordering::SeqCst);

    crate::println!("[SCHED] Preemptive scheduler ready (quantum=4, stack={}KB)", KERNEL_STACK_SIZE / 1024);
}

/// Создать задачу
pub fn spawn(name: &str, entry: fn(), priority: Priority) -> Option<u32> {
    let layout = Layout::from_size_align(KERNEL_STACK_SIZE, 16).ok()?;

    let mut guard = SCHEDULER.lock();
    let sched = match *guard {
        Some(ref mut s) => s,
        None => return None,
    };

    let (ptr, top) = alloc_kstack()?;
    let rsp = unsafe { ctx_switch::prepare_task_stack(top, entry as u64) };
    let id = sched.next_id;
    sched.next_id += 1;

    sched.tasks.push(Task {
        id,
        name: String::from(name),
        state: TaskState::Ready,
        priority,
        time_slices: 0,
        wake_time: None,
        entry: Some(entry),
        saved_rsp: rsp,
        kstack_ptr: ptr,
        kstack_layout: layout,
        kstack_top: Some(top),
        user_rsp: 0,
        user_rflags: 0x200,
        cpu_ns: 0,
        last_start_ns: 0,
        last_idle_ns: 0,
    });

    crate::println!("[SCHED] Task '{}' (id={}) spawned", name, id);
    Some(id)
}

pub fn exit_task(id: u32) {
    // Задачу 0 (kshell) нельзя завершить: на ней живёт сама оболочка.
    if id == 0 {
        crate::println!("[SCHED] refusing to exit task 0 (kshell)");
        return;
    }
    let mut guard = SCHEDULER.lock();
    if let Some(ref mut sched) = *guard {
        for task in &mut sched.tasks {
            if task.id == id {
                task.state = TaskState::Zombie;
                crate::println!("[SCHED] Task '{}' (id={}) exited", task.name, id);
                break;
            }
        }
    }
}

/// Завершить текущую задачу и немедленно уступить планировщику.
///
/// Вызывается из обработчиков исключений ring 3: возвращаться к упавшей
/// инструкции нельзя — она упадёт снова, и ядро зациклится.
pub fn kill_current_and_yield() {
    let id = current_task_id().unwrap_or(0);
    exit_task(id);
    yield_now();
}

pub fn sleep_task(id: u32, ticks: u64) {
    let mut guard = SCHEDULER.lock();
    if let Some(ref mut sched) = *guard {
        for task in &mut sched.tasks {
            if task.id == id {
                task.state = TaskState::Sleeping;
                task.wake_time = Some(sched.tick_count + ticks);
                break;
            }
        }
    }
}

pub fn wake_task(id: u32) {
    let mut guard = SCHEDULER.lock();
    if let Some(ref mut sched) = *guard {
        for task in &mut sched.tasks {
            if task.id == id && task.state == TaskState::Sleeping {
                task.state = TaskState::Ready;
                task.wake_time = None;
                break;
            }
        }
    }
}

pub fn yield_now() {
    unsafe { core::arch::asm!("int 0x81", options(nostack)); }
}

pub fn is_ready() -> bool {
    SCHED_READY.load(Ordering::SeqCst)
}

pub fn task_count() -> usize {
    let guard = SCHEDULER.lock();
    match *guard {
        Some(ref s) => s.tasks.len(),
        None => 0,
    }
}

/// Owned, read-only scheduler sample for task-context consumers (`top`/`ps`).
///
/// On this uniprocessor kernel IRQ masking prevents preemption during each
/// inspection. `try_lock` also avoids spinning if called with SCHEDULER already
/// held. No allocation, formatting or output occurs while the lock is held.
/// Allocations and conversion to owned names happen outside the IRQ sections;
/// callers must not invoke this allocating API from an interrupt handler.
/// `Busy` / `CapacityChanged` mean the caller should skip this sample or retry
/// later. Neither an error nor a successful sample changes scheduler state.
pub fn snapshot() -> Result<SchedulerSnapshot, SnapshotError> {
    let (count, name_bytes) = crate::interrupts::without_interrupts(|| {
        let guard = SCHEDULER.try_lock().ok_or(SnapshotError::Busy)?;
        let Some(sched) = guard.as_ref() else {
            return Ok((0, 0));
        };
        let bytes = sched.tasks.iter().try_fold(0usize, |bytes, task| {
            bytes.checked_add(task.name.len()).ok_or(SnapshotError::AllocationFailed)
        })?;
        Ok((sched.tasks.len(), bytes))
    })?;

    let mut buffer = policy::SnapshotBuffer::new(count, name_bytes)?;
    let mut result = crate::interrupts::without_interrupts(|| {
        let guard = SCHEDULER.try_lock().ok_or(SnapshotError::Busy)?;
        let sampled_at_ns = crate::timer::uptime_ns();
        let idle_ns = crate::timer::idle_ns();
        let mut result = SchedulerSnapshot {
            initialized: guard.is_some(),
            sampled_at_ns,
            idle_ns,
            tick_count: 0,
            switches: 0,
            current_task_id: None,
            tasks: Vec::new(),
        };
        if let Some(sched) = guard.as_ref() {
            result.tick_count = sched.tick_count;
            result.switches = sched.switches;
            result.current_task_id = sched.current.and_then(|i| sched.tasks.get(i)).map(|t| t.id);
            for (index, task) in sched.tasks.iter().enumerate() {
                let is_current = sched.current == Some(index);
                buffer.push(
                    TaskSnapshot {
                        id: task.id,
                        name: String::new(),
                        state: task.state,
                        priority: task.priority,
                        time_slices: task.time_slices,
                        wake_time: task.wake_time,
                        cpu_ns: policy::sample_cpu_ns(
                            task.cpu_ns,
                            task.last_start_ns,
                            task.last_idle_ns,
                            is_current,
                            sampled_at_ns,
                            idle_ns,
                        ),
                        is_current,
                    },
                    &task.name,
                )?;
            }
        }
        Ok(result)
    })?;
    result.tasks = buffer.finish()?;
    Ok(result)
}

pub fn list_tasks() -> Vec<(u32, String, &'static str)> {
    let guard = SCHEDULER.lock();
    let mut result = Vec::new();
    if let Some(ref sched) = *guard {
        for task in &sched.tasks {
            result.push((task.id, task.name.clone(), task.state.as_str()));
        }
    }
    result
}

/// Расширенный список задач для `top`: (pid, name, state, cpu_ns, slices).
pub fn list_tasks_detail() -> Vec<(u32, String, &'static str, u64, u64)> {
    let guard = SCHEDULER.lock();
    let mut result = Vec::new();
    if let Some(ref sched) = *guard {
        let now = crate::timer::uptime_ns();
        for task in &sched.tasks {
            let mut cpu = task.cpu_ns;
            // Текущая задача ещё не «вышла», добавляем время с последнего входа.
            if sched.current.map(|i| sched.tasks[i].id) == Some(task.id)
                && task.last_start_ns != 0
            {
                let wall = now.saturating_sub(task.last_start_ns);
                let idle = crate::timer::idle_ns().saturating_sub(task.last_idle_ns);
                cpu = cpu.saturating_add(wall.saturating_sub(idle));
            }
            result.push((task.id, task.name.clone(), task.state.as_str(), cpu, task.time_slices));
        }
    }
    result
}

pub fn stats() -> (u64, u64, usize) {
    let guard = SCHEDULER.lock();
    match *guard {
        Some(ref s) => (s.tick_count, s.switches, s.tasks.len()),
        None => (0, 0, 0),
    }
}

pub fn current_task_id() -> Option<u32> {
    let guard = SCHEDULER.lock();
    match *guard {
        Some(ref sched) => sched.current.and_then(|i| sched.tasks.get(i)).map(|t| t.id),
        None => None,
    }
}

fn idle_task_entry() {
    // Idle-задача обязана выполняться с включёнными прерываниями: иначе
    // первый же `hlt` с IF=0 останавливает таймер навсегда (heartbeat
    // прекращается, shell больше никогда не получает управления).
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
    loop {
        // `idle_wait` аккумулирует время в `timer::idle_ns`, поэтому top
        // не засчитывает простой idle-задачи как загрузку CPU.
        crate::timer::idle_wait();
    }
}

/// Получить верхушку kernel stack текущей задачи (для TSS.rsp0 / syscall)
pub fn get_kstack_top() -> Option<u64> {
    let guard = SCHEDULER.lock();
    match *guard {
        Some(ref sched) => sched.current
            .and_then(|i| sched.tasks.get(i))
            .and_then(|t| t.kstack_top),
        None => None,
    }
}
