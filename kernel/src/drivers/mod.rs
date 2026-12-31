pub mod pci;
mod pci_bar;
pub mod ahci;
mod ahci_protocol;
pub mod ide;
pub mod usb;
pub mod virtio_gpu;
pub mod nvme;
mod nvme_protocol;
pub mod e1000;
pub mod intel_lan;
pub mod rtl8139;
pub mod iwlwifi;

pub fn init() {
    pci::init();
    ahci::init();
    // IDE/PATA — legacy-режим SATA на старых платах (BIOS не в AHCI).
    ide::probe();
    nvme::init();
    usb::init();
    virtio_gpu::init();
    e1000::init();
    rtl8139::init();
    iwlwifi::init();
}
