use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

pub type ModuleId = u64;

/// Состояние модуля
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleState {
    Unloaded,
    Loaded,
    Initialized,
    Running,
    Stopped,
    Error,
}

/// Трейт модуля ядра
pub trait Module: Send + Sync {
    fn id(&self) -> ModuleId;
    fn name(&self) -> &str;
    fn version(&self) -> &str;
    fn author(&self) -> &str;
    fn description(&self) -> &str;
    
    fn init(&mut self) -> Result<(), &'static str> { Ok(()) }
    fn start(&mut self) -> Result<(), &'static str> { Ok(()) }
    fn stop(&mut self) -> Result<(), &'static str> { Ok(()) }
    fn cleanup(&mut self) -> Result<(), &'static str> { Ok(()) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInfo {
    pub id: ModuleId,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub state: ModuleState,
}

static MODULES: Mutex<Vec<ModuleInfo>> = Mutex::new(Vec::new());

pub fn init() {
    crate::println!("[KERNEL] Module subsystem initialized");
    
    // Регистрируем встроенные модули (built-in)
    register_builtin("vfs", crate::version::KERNEL_VERSION, "OneX01", "Virtual File System");
    register_builtin("console", crate::version::KERNEL_VERSION, "OneX01", "Console Manager");
    register_builtin("scheduler", crate::version::KERNEL_VERSION, "OneX01", "Kernel task scheduler");
}

fn register_builtin(name: &str, version: &str, author: &str, description: &str) {
    let mut modules = MODULES.lock();
    let id = modules.last().map_or(1, |module| module.id.saturating_add(1));
    let info = ModuleInfo {
        id,
        name: String::from(name),
        version: String::from(version),
        author: String::from(author),
        description: String::from(description),
        state: ModuleState::Initialized,
    };
    modules.push(info);
}

pub fn shutdown_all() {
    crate::println!("[KERNEL] Module registry contains metadata only; no unloadable module instances are registered");
}

pub fn list() -> Vec<ModuleInfo> {
    MODULES.lock().clone()
}

pub fn count() -> usize {
    MODULES.lock().len()
}
