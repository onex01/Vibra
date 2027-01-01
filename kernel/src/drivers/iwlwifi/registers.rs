//! CSR decoding for 7000/8000 PCIe devices. CSR reads need no NIC access request.
pub const GP_CNTRL: u64 = 0x24;
pub const HW_REV: u64 = 0x28;
pub const RESET: u64 = 0x20;
pub const RFKILL_RELEASED: u32 = 1 << 27;

/// CSR access requires a 32-bit or 64-bit memory BAR. Reject I/O and legacy
/// below-1-MiB or reserved memory encodings before deriving an MMIO pointer.
pub fn mmio_bar(low: u32) -> bool {
    low != u32::MAX && low & 1 == 0 && matches!((low >> 1) & 3, 0 | 2)
}

pub fn firmware(device: u16, revision: u32) -> Option<&'static str> {
    if revision == u32::MAX {
        return None;
    }
    match device {
        0x08b1 | 0x08b2 => Some("iwlwifi-7260-17.ucode"),
        0x095a | 0x095b if revision & 0xfff0 == 0x210 => Some("iwlwifi-7265D-29.ucode"),
        0x095a | 0x095b => Some("iwlwifi-7265-17.ucode"),
        0x24f3 | 0x24f4 => Some("iwlwifi-8000C-36.ucode"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_io_and_unsupported_memory_bar_types() {
        for flags in 0..16 {
            let expected = matches!(flags & 7, 0 | 4);
            assert_eq!(mmio_bar(0xf0000000 | flags), expected);
        }
        assert!(!mmio_bar(u32::MAX));
    }
    #[test]
    fn select_7265d_using_csr_type_instead_of_pci_revision() {
        assert_eq!(firmware(0x095b, 0x211), Some("iwlwifi-7265D-29.ucode"));
        assert_eq!(firmware(0x095b, 0x1234), Some("iwlwifi-7265-17.ucode"));
        assert_eq!(firmware(0x095b, u32::MAX), None);
        assert_eq!(firmware(0x1234, 0x211), None);
    }
}
