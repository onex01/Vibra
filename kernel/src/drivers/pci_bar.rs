/// Decode a memory BAR from its low dword and, for a 64-bit BAR, the next dword.
pub(super) fn memory_address(low: u32, high: u32) -> Option<u64> {
    let addr = u64::from(low & !0xf);
    match low & 7 {
        0 => Some(addr),
        4 => Some(addr | (u64::from(high) << 32)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_bar_preserves_the_high_dword_only_for_64_bit_bars() {
        assert_eq!(memory_address(0x0000_000c, 0x80), Some(0x80_0000_0000));
        assert_eq!(memory_address(0xabc0_0004, 1), Some(0x1_abc0_0000));
        assert_eq!(memory_address(0xabc0_0008, 1), Some(0xabc0_0000));
        assert_eq!(memory_address(0xabc0_0001, 1), None);
        assert_eq!(memory_address(0xabc0_0006, 1), None);
    }
}
