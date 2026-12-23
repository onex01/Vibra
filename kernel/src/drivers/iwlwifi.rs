//! Initial PCI identification for Intel Wireless 7260/7265/8260 adapters.
//!
//! These devices share Intel's iwlwifi firmware family, but their device
//! generations use different firmware and command interfaces. This module
//! deliberately only identifies supported PCI IDs until DMA, firmware loading,
//! and the 802.11 control/data path are implemented.

use super::pci::PciDevice;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Iwl7260,
    Iwl7265,
    Iwl8260,
}

#[derive(Clone, Copy)]
pub struct Adapter {
    pub pci: PciDevice,
    pub family: Family,
    pub firmware_requirement: &'static str,
}

fn identify(device: PciDevice) -> Option<Adapter> {
    if device.vendor_id != 0x8086 {
        return None;
    }

    let (family, firmware_requirement) = match device.device_id {
        0x08B1 | 0x08B2 => (Family::Iwl7260, "iwlwifi-7260-17.ucode"),
        0x095A | 0x095B => (Family::Iwl7265, "7265: iwlwifi-7265-17.ucode; 7265D: iwlwifi-7265D-29.ucode (revision-specific)"),
        0x24F3 | 0x24F4 => (Family::Iwl8260, "iwlwifi-8000C-36.ucode"),
        _ => return None,
    };

    Some(Adapter { pci: device, family, firmware_requirement })
}

pub fn supported_adapters() -> alloc::vec::Vec<Adapter> {
    super::pci::find_all_devices_by_vendor(0x8086)
        .into_iter()
        .filter_map(identify)
        .collect()
}

pub fn init() {
    let adapters = supported_adapters();
    if adapters.is_empty() {
        return;
    }

    for adapter in adapters {
        crate::println!(
            "[iwlwifi] Intel {:?} PCI {:02X}:{:02X}.{} ({:04X}:{:04X}); firmware {} required, driver data path unavailable",
            adapter.family,
            adapter.pci.bus,
            adapter.pci.dev,
            adapter.pci.func,
            adapter.pci.vendor_id,
            adapter.pci.device_id,
            adapter.firmware_requirement,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pci(device_id: u16) -> PciDevice {
        PciDevice {
            bus: 0,
            dev: 0,
            func: 0,
            vendor_id: 0x8086,
            device_id,
            class: 0x02,
            subclass: 0x80,
            prog_if: 0,
            header_type: 0,
            bar0: 0,
            bar1: 0,
            bar2: 0,
            bar3: 0,
            bar4: 0,
            bar5: 0,
            bar_phys: [0; 6],
            irq: 0,
        }
    }

    #[test]
    fn maps_requested_families_to_firmware() {
        assert_eq!(identify(pci(0x08B1)).unwrap().firmware_requirement, "iwlwifi-7260-17.ucode");
        assert!(identify(pci(0x095A)).unwrap().firmware_requirement.contains("revision-specific"));
        assert_eq!(identify(pci(0x24F3)).unwrap().firmware_requirement, "iwlwifi-8000C-36.ucode");
        assert!(identify(pci(0x9999)).is_none());
    }

    #[test]
    fn does_not_claim_non_intel_devices_with_matching_id() {
        let mut device = pci(0x08B1);
        device.vendor_id = 0x1234;
        assert!(identify(device).is_none());
    }
}
