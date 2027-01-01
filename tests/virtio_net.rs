#![allow(dead_code)]
extern crate alloc;
pub use std::println;
mod memory {
    pub mod dma {
        pub struct DmaBuffer {
            pointer: *mut u8,
            layout: std::alloc::Layout,
            physical: usize,
        }
        impl DmaBuffer {
            pub fn allocate(size: usize) -> Option<Self> {
                let layout = std::alloc::Layout::from_size_align(size, 4096).ok()?;
                let pointer = unsafe { std::alloc::alloc_zeroed(layout) };
                if pointer.is_null() {
                    return None;
                }
                static NEXT: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0x100000);
                let physical =
                    NEXT.fetch_add((size + 4095) & !4095, std::sync::atomic::Ordering::Relaxed);
                Some(Self {
                    pointer,
                    layout,
                    physical,
                })
            }
            pub fn physical_address(&self) -> usize {
                self.physical
            }
            pub fn as_ptr(&self) -> *const u8 {
                self.pointer
            }
        }
        impl Drop for DmaBuffer {
            fn drop(&mut self) {
                unsafe {
                    std::alloc::dealloc(self.pointer, self.layout);
                }
            }
        }
    }
}
pub mod pci {
    pub struct PciDevice {
        pub header_type: u8,
        pub bar0: u32,
        pub bus: u8,
        pub dev: u8,
        pub func: u8,
    }
    pub fn find_device_by_id(_: u16, _: u16) -> Option<PciDevice> {
        unreachable!("unexpected PCI access")
    }
    pub unsafe fn pci_read_u8_config(_: u8, _: u8, _: u8, _: u8) -> u8 {
        unreachable!("unexpected PCI access")
    }
    pub unsafe fn pci_read_u16_config(_: u8, _: u8, _: u8, _: u8) -> u16 {
        unreachable!("unexpected PCI access")
    }
    pub unsafe fn enable_io_bus_master(_: u8, _: u8, _: u8) {
        unreachable!("unexpected PCI access")
    }
}
#[path = "../kernel/src/drivers/virtio_net.rs"]
mod virtio_net;
#[path = "../kernel/src/drivers/virtio_net_protocol.rs"]
mod virtio_net_protocol;
