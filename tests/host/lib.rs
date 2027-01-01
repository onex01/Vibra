//! Хостовый стенд. Файловые системы и команды компилируются из исходников ядра.
#![cfg(test)]

extern crate alloc;
use std::cell::Cell;
pub use std::println;

mod exfat_image_write;
mod ext2_image_write;
mod file_operations;
mod vibrafs;
#[path = "../../kernel/src/boot_log/append.rs"]
mod log_append;
#[path = "../../kernel/src/boot_log/query.rs"]
mod log_query;
#[path = "../../kernel/src/drivers/ahci_protocol.rs"]
mod ahci_protocol;
#[path = "../../kernel/src/commands/cp.rs"]
mod cp;
#[path = "../../kernel/src/timer/deadline.rs"]
mod deadline;
#[path = "../../kernel/src/fs/mod.rs"]
pub mod fs;
#[path = "../../kernel/src/users/mod.rs"]
pub mod users;
#[path = "../log_policy.rs"]
mod log_policy;
#[path = "../../kernel/src/commands/ls.rs"]
mod ls;
mod ls_metadata;
pub mod memdisk;
mod net { pub fn poll_recv_once() {} pub mod netlog { pub fn poll() {} } pub mod profile { include!("../../kernel/src/net/profile.rs"); } }
#[path = "../mount_args.rs"]
mod mount_args;
#[path = "../../kernel/src/commands/mv.rs"]
mod mv;
#[path = "../../kernel/src/drivers/nvme_protocol.rs"]
mod nvme_protocol;
#[allow(dead_code)]
#[path = "../../kernel/src/drivers/nvme.rs"]
mod nvme;
#[path = "../../kernel/src/drivers/pci_bar.rs"]
mod pci_bar;
#[path = "../../kernel/src/timer/rtc.rs"]
#[allow(dead_code)]
pub(crate) mod rtc;
#[path = "../../kernel/src/commands/touch.rs"]
mod touch;
#[path = "../../kernel/src/commands/umount.rs"]
mod umount;
#[path = "../../kernel/src/commands/transfer.rs"]
mod transfer;

pub enum CmdResult {
    Ok,
}

mod framebuffer {
    pub const COLOR_GREEN: u32 = 1;
    pub const COLOR_RED: u32 = 2;
    pub const COLOR_YELLOW: u32 = 3;
    pub const COLOR_CYAN: u32 = 4;
    pub const COLOR_WHITE: u32 = 5;
    #[derive(Default)]
    pub struct Console(pub String);
    impl Console {
        pub fn print(&mut self, text: &str) {
            self.0.push_str(text)
        }
        pub fn print_colored(&mut self, text: &str, _: u32) {
            self.print(text)
        }
        pub fn print_num(&mut self, value: usize) {
            self.print(&value.to_string());
        }
        pub fn put_char(&mut self, c: char) {
            self.0.push(c)
        }
    }
}

mod acpi {
    pub struct Info {
        pub rtc_century_index: Option<u8>,
    }
    pub fn get() -> Option<Info> { None }
}

mod timer {
    pub(crate) use crate::rtc;
    pub fn wall_clock() -> Option<rtc::DateTime> { Some(rtc::DateTime::from_unix(1_800_000_000)) }
    pub fn uptime_ns() -> u64 { uptime_ms() * 1_000_000 }
    pub fn tsc_hz() -> Option<u64> { unreachable!("unexpected NVMe I/O") }
    pub struct Clock {
        pub rtc: Option<Rtc>,
    }
    pub struct Rtc {
        pub year: u16,
        pub month: u8,
        pub day: u8,
        pub hour: u8,
        pub minute: u8,
        pub second: u8,
    }
    pub fn clock_info() -> Clock {
        Clock {
            rtc: Some(Rtc {
                year: 2026,
                month: 5,
                day: 1,
                hour: 12,
                minute: 0,
                second: 0,
            }),
        }
    }
    pub fn uptime_ms() -> u64 {
        1234
    }
}

mod pci {
    pub struct Device {
        pub bus: u8, pub dev: u8, pub func: u8, pub vendor_id: u16, pub device_id: u16,
    }
    impl Device {
        pub fn bar0_phys(&self) -> u64 { unreachable!("unexpected NVMe MMIO") }
    }
    pub fn find_device(_: u8, _: u8) -> Option<Device> { None }
    pub unsafe fn enable_bus_master(_: u8, _: u8, _: u8) { unreachable!("unexpected NVMe MMIO") }
}

mod memory {
    pub mod dma {
        pub struct DmaBuffer;
        impl DmaBuffer {
            pub fn allocate(_: usize) -> Option<Self> { unreachable!("unexpected NVMe DMA") }
            pub fn as_mut_slice(&mut self) -> &mut [u8] { unreachable!("unexpected NVMe DMA") }
            pub fn physical_address(&self) -> usize { unreachable!("unexpected NVMe DMA") }
        }
    }
    pub mod paging {
        pub fn dma_address(_: u64) -> Option<u64> { unreachable!("unexpected NVMe DMA") }
        pub fn hhdm_offset() -> u64 { unreachable!("unexpected NVMe MMIO") }
        pub fn virt_to_phys(_: u64) -> Option<u64> { unreachable!("unexpected NVMe MMIO") }
    }
}

thread_local! { static CANCEL_AFTER: Cell<Option<usize>> = const { Cell::new(None) }; }
fn poll_cancel() -> bool {
    let n = CANCEL_AFTER.get();
    CANCEL_AFTER.set(n.and_then(|v| v.checked_sub(1)));
    n == Some(0)
}

#[path = "../../kernel/src/drivers/intel_lan.rs"]
pub mod intel_lan;

#[path = "../../kernel/src/random.rs"]
pub mod random;

#[path = "../../kernel/src/drivers/iwlwifi/firmware.rs"]
mod wifi_firmware;

#[path = "../../kernel/src/drivers/iwlwifi/registers.rs"]
#[allow(dead_code)]
mod wifi_registers;

#[path = "../../kernel/src/drivers/virtio_net_protocol.rs"]
#[allow(dead_code)]
mod virtio_net_protocol;
