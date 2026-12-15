pub mod pci {
    pub unsafe fn pci_read_u32_config(_: u8, _: u8, _: u8, _: u8) -> u32 { 0 }
    pub unsafe fn pci_write_u32_config(_: u8, _: u8, _: u8, _: u8, _: u32) {}
    pub unsafe fn pci_write_u8_config(_: u8, _: u8, _: u8, _: u8, _: u8) {}
    pub unsafe fn enable_bus_master(_: u8, _: u8, _: u8) {}
}

#[path = "usb_host/usb.rs"]
pub mod usb;
