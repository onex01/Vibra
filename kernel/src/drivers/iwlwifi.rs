//! Initial PCI identification for Intel Wireless 7260/7265/8260 adapters.
//!
//! These devices share Intel's iwlwifi firmware family, but their device
//! generations use different firmware and command interfaces. This module
//! deliberately only identifies supported PCI IDs until DMA, firmware loading,
//! and the 802.11 control/data path are implemented.

use super::pci::PciDevice;
pub mod firmware;
pub mod registers;
pub use firmware::{Error as FirmwareError, Summary as FirmwareSummary};

/// Inspect a caller-supplied, uncompressed firmware file without loading it.
pub fn firmware_check(path: &str) -> Result<FirmwareSummary, FirmwareError> {
    let mut file = crate::fs::open_file(path).map_err(|_| FirmwareError::Io)?;
    let result = firmware::inspect(file.size(), |buffer| {
        if crate::poll_cancel() {
            return Err(FirmwareError::Cancelled);
        }
        file.read(buffer).map_err(|_| FirmwareError::Io)
    });
    let close = file.close().map_err(|_| FirmwareError::Io);
    let summary = result?;
    close?;
    Ok(summary)
}

/// Passive register inventory. Do not enable MMIO, wake the radio, reset, or DMA.
pub fn diagnostics() -> alloc::vec::Vec<alloc::string::String> {
    use super::pci;
    use crate::memory::paging;
    use alloc::format;
    let mut lines = alloc::vec::Vec::new();
    for adapter in supported_adapters() {
        let d = adapter.pci;
        let command = unsafe { pci::pci_read_u16_config(d.bus, d.dev, d.func, 4) };
        lines.push(format!(
            "Intel {:?} {:02x}:{:02x}.{} {:04x}:{:04x} PCI_CMD={command:04x} BAR0={:#x}",
            adapter.family,
            d.bus,
            d.dev,
            d.func,
            d.vendor_id,
            d.device_id,
            d.bar0_phys()
        ));
        let snapshot = (|| -> Option<(u32, u32, u32)> {
            if command == 0xffff || command & 2 == 0 {
                return None;
            }
            let live_bar = unsafe {
                pci::pci_read_u16_config(d.bus, d.dev, d.func, 0x10)
            };
            if d.header_type & 0x7f != 0
                || !registers::mmio_bar(d.bar0)
                || !registers::mmio_bar(u32::from(live_bar))
            {
                return None;
            }
            // Power management capability must confirm D0 before touching CSR.
            let read = |off| unsafe { pci::pci_read_u8_config(d.bus, d.dev, d.func, off) };
            if read(6) & 0x10 == 0 {
                return None;
            }
            let mut cap = read(0x34);
            let mut d0 = false;
            for _ in 0..48 {
                if !(0x40..=0xf8).contains(&cap) || cap & 3 != 0 {
                    break;
                }
                if read(cap) == 1 {
                    d0 = read(cap + 4) & 3 == 0;
                    break;
                }
                cap = read(cap + 1);
            }
            if !d0 {
                return None;
            }
            let physical = d.bar0_phys();
            if physical == 0 || physical & 0xfff != 0 || d.bar_phys_from_config(0) != physical {
                return None;
            }
            let base = paging::hhdm_offset().checked_add(physical)?;
            if paging::virt_to_phys(base) != Some(physical) {
                return None;
            }
            let csr = |offset| unsafe { core::ptr::read_volatile((base + offset) as *const u32) };
            Some((
                csr(registers::HW_REV),
                csr(registers::GP_CNTRL),
                csr(registers::RESET),
            ))
        })();
        match snapshot {
            Some((revision, gp, reset)) if revision != u32::MAX && gp != u32::MAX => {
                lines.push(format!(
                    "CSR_HW_REV={revision:08x} GP_CNTRL={gp:08x} RESET={reset:08x} rfkill={}",
                    if gp & registers::RFKILL_RELEASED == 0 {
                        "blocked"
                    } else {
                        "released"
                    }
                ));
                if let Some(name) = registers::firmware(d.device_id, revision) {
                    lines.push(format!("firmware {name}"));
                }
            }
            _ => lines.push(format!(
                "CSR unavailable or D0/MMIO unconfirmed; {}",
                adapter.firmware_requirement
            )),
        }
        lines.push(format!(
            "Firmware execution, scan, association and Wi-Fi data path unavailable"
        ));
    }
    if lines.is_empty() {
        lines.push(format!("No Intel 7260/7265/8260 adapter detected"));
    }
    lines
}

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
        0x095A | 0x095B => (
            Family::Iwl7265,
            "7265: iwlwifi-7265-17.ucode; 7265D: iwlwifi-7265D-29.ucode (revision-specific)",
        ),
        0x24F3 | 0x24F4 => (Family::Iwl8260, "iwlwifi-8000C-36.ucode"),
        _ => return None,
    };

    Some(Adapter {
        pci: device,
        family,
        firmware_requirement,
    })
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
        assert_eq!(
            identify(pci(0x08B1)).unwrap().firmware_requirement,
            "iwlwifi-7260-17.ucode"
        );
        assert!(identify(pci(0x095A))
            .unwrap()
            .firmware_requirement
            .contains("revision-specific"));
        assert_eq!(
            identify(pci(0x24F3)).unwrap().firmware_requirement,
            "iwlwifi-8000C-36.ucode"
        );
        assert!(identify(pci(0x9999)).is_none());
    }

    #[test]
    fn does_not_claim_non_intel_devices_with_matching_id() {
        let mut device = pci(0x08B1);
        device.vendor_id = 0x1234;
        assert!(identify(device).is_none());
    }
}
