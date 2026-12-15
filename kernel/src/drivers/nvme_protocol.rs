//! Limits of the NVM command path: one 4 KiB page per I/O, no metadata.

pub const PRP_PAGE: usize = 4096;

pub fn namespace_geometry(data: &[u8; PRP_PAGE]) -> Option<(u64, u32)> {
    let blocks = u64::from_le_bytes(data[..8].try_into().ok()?);
    let nlbaf = data[25]; // Zero-based number of advertised formats.
    let flbas = data[26];
    let index = (flbas & 0x0f) | ((flbas & 0x60) >> 1);
    // Reject reserved FLBAS bit, extended LBAs and enabled protection information.
    if flbas & 0x90 != 0 || data[29] & 7 != 0 || nlbaf > 63 || index > nlbaf {
        return None;
    }
    let offset = 128 + usize::from(index) * 4;
    let metadata = u16::from_le_bytes(data[offset..offset + 2].try_into().ok()?);
    let block_size = match data[offset + 2] {
        9 => 512,
        12 => PRP_PAGE as u32,
        _ => return None,
    };
    if metadata != 0 || blocks == 0 || blocks.checked_mul(u64::from(block_size)).is_none() {
        return None;
    }
    Some((blocks, block_size))
}

pub fn prp_transfer_fits(block_size: u32, blocks: u32, address: u64) -> bool {
    matches!(block_size, 512 | 4096)
        && blocks != 0
        && blocks <= PRP_PAGE as u32 / block_size
        && address % PRP_PAGE as u64 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identify(index: u8, lbads: u8, metadata: u16) -> [u8; PRP_PAGE] {
        let mut data = [0; PRP_PAGE];
        data[..8].copy_from_slice(&100u64.to_le_bytes());
        data[25] = index;
        data[26] = (index & 0x0f) | ((index & 0x30) << 1);
        let offset = 128 + usize::from(index) * 4;
        data[offset..offset + 2].copy_from_slice(&metadata.to_le_bytes());
        data[offset + 2] = lbads;
        data
    }

    #[test]
    fn fmt_selects_full_flbas_and_rejects_data_or_metadata_the_prp_cannot_hold() {
        assert_eq!(namespace_geometry(&identify(0, 9, 0)), Some((100, 512)));
        for index in [16, 32, 63] {
            let mut data = identify(index, 12, 0);
            data[128 + 2] = 9; // A low-nibble-only parser would select the wrong format.
            assert_eq!(namespace_geometry(&data), Some((100, 4096)));
            data[25] = index - 1;
            assert_eq!(namespace_geometry(&data), None);
        }
        for lbads in [0, 8, 10, 11, 13, 16, 255] {
            assert_eq!(namespace_geometry(&identify(0, lbads, 0)), None);
        }
        for flags in [0, 0x10] {
            let mut data = identify(0, 12, 8);
            data[26] |= flags;
            assert_eq!(namespace_geometry(&data), None);
        }
        let mut data = identify(0, 9, 0);
        data[29] = 1;
        assert_eq!(namespace_geometry(&data), None);
        data[29] = 0;
        data[..8].fill(0xff);
        assert_eq!(namespace_geometry(&data), None);
    }

    #[test]
    fn single_prp_requires_an_aligned_page_and_a_whole_supported_block() {
        assert!(prp_transfer_fits(512, 8, 0x2000));
        assert!(prp_transfer_fits(4096, 1, 0x2000));
        for (size, blocks, address) in [(512, 9, 0x2000), (4096, 2, 0x2000), (8192, 1, 0x2000),
            (4096, 1, 0x2001), (512, 0, 0x2000), (0, 1, 0x2000)] {
            assert!(!prp_transfer_fits(size, blocks, address));
        }
    }
}
