#![allow(dead_code)]

extern crate alloc;
pub use std::println;

#[path = "../kernel/src/kernel/device.rs"]
mod device;
#[path = "../kernel/src/kernel/driver.rs"]
mod driver;
#[path = "../kernel/src/kernel/module.rs"]
mod module;

mod version {
    pub const KERNEL_VERSION: &str = "test";
}

#[test]
fn device_registry_returns_owned_metadata_snapshots() {
    let id = device::register("registry-test-console", device::DeviceType::Console);
    let devices = device::list();
    let entry = devices.iter().find(|entry| entry.id == id).unwrap();
    assert_eq!(entry.name, "registry-test-console");
    assert_eq!(entry.device_type, device::DeviceType::Console);
    assert_eq!(entry.state, device::DeviceState::Uninitialized);
}

#[test]
fn module_registry_returns_full_builtin_metadata() {
    module::init();
    let modules = module::list();
    assert!(modules.iter().any(|entry| {
        entry.name == "scheduler"
            && entry.description == "Kernel task scheduler"
            && entry.state == module::ModuleState::Initialized
    }));
}

#[test]
fn driver_registry_lists_owned_registration_metadata() {
    let id = driver::register("registry-test-driver", "1", &[device::DeviceType::Disk]);
    let drivers = driver::list();
    let entry = drivers.iter().find(|entry| entry.id == id).unwrap();
    assert_eq!(entry.name, "registry-test-driver");
    assert_eq!(entry.supported_types, [device::DeviceType::Disk]);
}
