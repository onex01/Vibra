pub mod pci {
    use std::cell::RefCell;
    thread_local! {
        static CONFIG: RefCell<[u32; 64]> = const { RefCell::new([0; 64]) };
        static WRITES: RefCell<Vec<(u8, u32)>> = const { RefCell::new(Vec::new()) };
    }
    pub fn set_config(values: &[(u8, u32)]) {
        CONFIG.with(|config| {
            let mut config = config.borrow_mut();
            *config = [0; 64];
            for &(offset, value) in values { config[offset as usize / 4] = value; }
        });
        WRITES.with(|writes| writes.borrow_mut().clear());
    }
    pub fn writes() -> Vec<(u8, u32)> { WRITES.with(|writes| writes.borrow().clone()) }
    pub unsafe fn pci_read_u32_config(_: u8, _: u8, _: u8, offset: u8) -> u32 {
        CONFIG.with(|config| config.borrow()[offset as usize / 4])
    }
    pub unsafe fn pci_write_u32_config(_: u8, _: u8, _: u8, offset: u8, value: u32) {
        WRITES.with(|writes| writes.borrow_mut().push((offset, value)));
        CONFIG.with(|config| config.borrow_mut()[offset as usize / 4] = value);
    }
    pub unsafe fn pci_write_u8_config(_: u8, _: u8, _: u8, _: u8, _: u8) {}
    pub unsafe fn enable_bus_master(_: u8, _: u8, _: u8) {}
}

#[path = "usb_host/usb.rs"]
pub mod usb;
