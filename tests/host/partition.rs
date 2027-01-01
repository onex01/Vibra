use super::*;
use crate::memdisk::MemDisk;

fn test_disk(block_size: usize, blocks: usize) -> MemDisk {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        state.sector_size = block_size;
        state.image = vec![0; block_size * blocks];
    }
    disk
}

fn mbr_at(image: &mut [u8], block_size: usize, lba: usize) -> &mut [u8] {
    let sector = &mut image[lba * block_size..][..512];
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
    sector
}

fn set_mbr_entry(sector: &mut [u8], slot: usize, ty: u8, start: u32, count: u32) {
    let offset = 446 + slot * 16;
    sector[offset + 4] = ty;
    put32(sector, offset + 8, start);
    put32(sector, offset + 12, count);
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn seal_header(header: &mut [u8]) {
    put32(header, 16, 0);
    put32(header, 16, crc32(header));
}

const GPT_BLOCKS: usize = 1024;
const PRIMARY_HEADER: usize = 1;
const PRIMARY_TABLE: usize = 2;
const BACKUP_HEADER: usize = GPT_BLOCKS - 1;
const BACKUP_TABLE: usize = 950; // Пять свободных блоков перед заголовком при 512 B/LBA.
const ENTRIES: usize = 257; // Неполный последний блок массива на 512 B и 4Kn.
const ENTRY_BYTES: usize = 128;
const FIRST_USABLE: u64 = 67;
const LAST_USABLE: u64 = BACKUP_TABLE as u64 - 1;

fn header_at(image: &mut [u8], block_size: usize, lba: usize) -> &mut [u8] {
    &mut image[block_size * lba..][..92]
}

fn gpt_disk(block_size: usize, partitions: &[(usize, u64, u64)]) -> MemDisk {
    let disk = test_disk(block_size, GPT_BLOCKS);
    {
        let image = &mut disk.0.lock().unwrap().image;
        set_mbr_entry(mbr_at(image, block_size, 0), 0, 0xee, 1, BACKUP_HEADER as u32);
        let mut entries = vec![0; ENTRIES * ENTRY_BYTES];
        for &(index, first, last) in partitions {
            let entry = &mut entries[index * ENTRY_BYTES..][..ENTRY_BYTES];
            entry[0] = 1;
            put64(entry, 32, first);
            put64(entry, 40, last);
        }
        for (here, alternate, table) in [
            (PRIMARY_HEADER, BACKUP_HEADER, PRIMARY_TABLE),
            (BACKUP_HEADER, PRIMARY_HEADER, BACKUP_TABLE),
        ] {
            image[table * block_size..][..entries.len()].copy_from_slice(&entries);
            let header = header_at(image, block_size, here);
            header[..8].copy_from_slice(GPT_SIG);
            put32(header, 8, 0x0001_0000);
            put32(header, 12, 92);
            put64(header, 24, here as u64);
            put64(header, 32, alternate as u64);
            put64(header, 40, FIRST_USABLE);
            put64(header, 48, LAST_USABLE);
            put64(header, 72, table as u64);
            put32(header, 80, ENTRIES as u32);
            put32(header, 84, ENTRY_BYTES as u32);
            put32(header, 88, crc32(&entries));
            seal_header(header);
        }
    }
    disk
}

#[test]
fn malformed_mbr_never_becomes_a_usable_window_or_superfloppy() {
    let mut disk = MemDisk::fat32();
    let set_entry = |index, start, count| {
        set_mbr_entry(&mut disk.0.lock().unwrap().image, index, 0x0c, start, count);
    };
    set_entry(0, 120, 8);
    assert_eq!(read_partitions(&mut disk.clone(), 128).unwrap()[0].start_lba, 120);
    set_entry(1, 125, 3);
    assert!(read_partitions(&mut disk.clone(), 128).is_err()); // overlaps
    set_entry(1, 129, 1);
    assert!(read_partitions(&mut disk.clone(), 128).is_err()); // outside disk
    set_entry(1, 0, 1);
    assert!(read_partitions(&mut disk.clone(), 128).is_err());
    disk.0.lock().unwrap().fail_read = Some(0);
    assert!(matches!(read_partitions(&mut disk, 128), Err(FsError::IoError)));
}

#[test]
fn gpt_indices_do_not_alias_after_255_and_primary_table_crc_is_checked() {
    let mut disk = gpt_disk(512, &[(0, 500, 500), (255, 510, 510), (256, 520, 520)]);
    let parts = read_partitions(&mut disk, GPT_BLOCKS as u64).unwrap();
    let names: Vec<_> = parts.iter().map(|p| part_name("sdaa", p.index)).collect();
    assert_eq!(names, ["sdaa1", "sdaa256", "sdaa257"]);
    assert!(matches!(read_partitions(&mut disk, 520), Err(FsError::InvalidPath)));
    disk.0.lock().unwrap().image[PRIMARY_TABLE * 512 + ENTRY_BYTES] ^= 0x80;
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));
}

#[test]
fn gpt_usable_range_is_inclusive_and_uses_device_blocks() {
    for block_size in [512, 4096] {
        let ratio = (block_size / 512) as u64;
        let capacity = GPT_BLOCKS as u64 * ratio;
        let mut disk = gpt_disk(block_size, &[(0, FIRST_USABLE, LAST_USABLE)]);
        let parts = read_partitions(&mut disk, capacity).unwrap();
        assert_eq!(parts[0].start_lba, FIRST_USABLE * ratio);
        assert_eq!(parts[0].sectors, (LAST_USABLE - FIRST_USABLE + 1) * ratio);
        for (first, last) in [(FIRST_USABLE - 1, FIRST_USABLE), (LAST_USABLE, LAST_USABLE + 1)] {
            let mut disk = gpt_disk(block_size, &[(0, first, last)]);
            assert!(matches!(read_partitions(&mut disk, capacity), Err(FsError::InvalidPath)),
                "block size {block_size}, partition {first}..={last}");
        }
    }
}

#[test]
fn gpt_rejects_crc_valid_primary_geometry_before_reading_tables() {
    for (offset, value) in [
        (24, 2),                     // MyLBA does not match the primary header.
        (32, GPT_BLOCKS as u64),     // AlternateLBA outside the device.
        (32, 1),                     // AlternateLBA aliases the primary header.
        (40, FIRST_USABLE - 1),      // Usable range includes the partial last table block.
        (40, LAST_USABLE + 1),       // Inverted usable range.
        (48, BACKUP_HEADER as u64),  // Usable range includes the backup header.
        (72, 0),                     // Table starts in the protective MBR.
        (72, 1),                     // Table starts in the primary header.
        (72, u64::MAX),              // Table end overflows.
    ] {
        let mut disk = gpt_disk(512, &[]);
        {
            let mut state = disk.0.lock().unwrap();
            let header = header_at(&mut state.image, 512, PRIMARY_HEADER);
            put64(header, offset, value);
            seal_header(header);
        }
        assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)),
            "primary header field at {offset}: {value}");
        assert_eq!(disk.0.lock().unwrap().reads, 2); // PMBR + primary header.
    }
}

#[test]
fn gpt_rejects_crc_valid_backup_geometry_before_reading_tables() {
    for (offset, value) in [
        (24, BACKUP_HEADER as u64 - 1),
        (32, 2),
        (40, FIRST_USABLE + 1),
        (48, LAST_USABLE - 1),
        (72, PRIMARY_TABLE as u64),
        (72, LAST_USABLE),           // Backup table starts in the usable range.
        (72, BACKUP_TABLE as u64 + 9), // Partial last table block hits the backup header.
        (72, GPT_BLOCKS as u64),     // Backup table starts outside the device.
        (72, u64::MAX),
    ] {
        let mut disk = gpt_disk(512, &[]);
        {
            let mut state = disk.0.lock().unwrap();
            let header = header_at(&mut state.image, 512, BACKUP_HEADER);
            put64(header, offset, value);
            seal_header(header);
        }
        assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)),
            "backup header field at {offset}: {value}");
        assert_eq!(disk.0.lock().unwrap().reads, 3); // PMBR + both headers.
    }
}

#[test]
fn gpt_rejects_a_corrupt_backup_header() {
    let mut disk = gpt_disk(512, &[(0, FIRST_USABLE, LAST_USABLE)]);
    disk.0.lock().unwrap().image[BACKUP_HEADER * 512 + 16] ^= 0x80;
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));
}

#[test]
fn gpt_rejects_overlapping_partitions_after_validating_table_crcs() {
    let mut disk = gpt_disk(512, &[(0, 100, 109), (1, 110, 120)]);
    assert_eq!(read_partitions(&mut disk, GPT_BLOCKS as u64).unwrap().len(), 2);

    let mut disk = gpt_disk(512, &[(0, 100, 110), (1, 105, 120)]);
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));

    // Adjacent half-open extents remain valid.
    let mut disk = gpt_disk(512, &[(0, 100, 109), (1, 110, 120)]);
    assert_eq!(read_partitions(&mut disk, GPT_BLOCKS as u64).unwrap().len(), 2);
}

#[test]
fn ebr_cannot_read_a_metadata_block_inside_an_earlier_data_partition() {
    for block_size in [512, 4096] {
        let ratio = (block_size / 512) as u64;
        for use_primary in [false, true] {
            let mut disk = test_disk(block_size, 128);
            {
                let image = &mut disk.0.lock().unwrap().image;
                let mbr = mbr_at(image, block_size, 0);
                set_mbr_entry(mbr, 0, 0x0f, 10, 80);
                let first_ebr = mbr_at(image, block_size, 10);
                set_mbr_entry(first_ebr, 1, 0x0f, 20, 60); // Next EBR at LBA 30.
                if use_primary {
                    set_mbr_entry(mbr_at(image, block_size, 0), 1, 0x0c, 20, 11);
                } else {
                    set_mbr_entry(first_ebr, 0, 0x0c, 10, 11);
                }
                set_mbr_entry(mbr_at(image, block_size, 30), 0, 0x0c, 1, 10);
            }
            // Distinguishes a geometry rejection from an I/O failure at the claimed EBR.
            disk.0.lock().unwrap().fail_read = Some(30 * ratio);
            assert!(matches!(read_partitions(&mut disk, 128 * ratio), Err(FsError::InvalidPath)));
            assert_eq!(disk.0.lock().unwrap().reads, 2);

            // Keep the EBR immediately after the data partition: valid half-open boundary.
            {
                let mut state = disk.0.lock().unwrap();
                state.fail_read = None;
                let (lba, slot, start) = if use_primary { (0, 1, 20) } else { (10, 0, 10) };
                set_mbr_entry(mbr_at(&mut state.image, block_size, lba), slot, 0x0c, start, 10);
            }
            let parts = read_partitions(&mut disk, 128 * ratio).unwrap();
            assert_eq!(parts[1].start_lba, 31 * ratio);
        }
    }
}

#[test]
fn ebr_rejects_new_data_covering_an_already_read_metadata_block() {
    let mut disk = test_disk(512, 128);
    {
        let image = &mut disk.0.lock().unwrap().image;
        set_mbr_entry(mbr_at(image, 512, 0), 0, 0x0f, 10, 80);
        set_mbr_entry(mbr_at(image, 512, 10), 1, 0x0f, 40, 40); // LBA 50.
        set_mbr_entry(mbr_at(image, 512, 50), 1, 0x0f, 20, 60); // Back to LBA 30.
        set_mbr_entry(mbr_at(image, 512, 30), 0, 0x0c, 10, 11); // Data at LBA 40..=50.
    }
    assert!(matches!(read_partitions(&mut disk, 128), Err(FsError::InvalidPath)));
    set_mbr_entry(mbr_at(&mut disk.0.lock().unwrap().image, 512, 30), 0, 0x0c, 10, 10);
    let parts = read_partitions(&mut disk, 128).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!((parts[0].start_lba, parts[0].sectors), (40, 10));
}

#[test]
fn gpt_reads_each_copy_once_and_excludes_last_block_padding() {
    for ss in [512, 2048, 4096] {
        let capacity = (GPT_BLOCKS * ss / 512) as u64;
        let mut disk = gpt_disk(ss, &[(256, 100, 110)]);
        let bytes = ENTRIES * ENTRY_BYTES;
        let end = BACKUP_TABLE * ss + bytes;
        disk.0.lock().unwrap().image[end] ^= 0xff;
        let parts = read_partitions(&mut disk, capacity).unwrap();
        assert_eq!(parts[0].start_lba, 100 * (ss / 512) as u64);
        assert_eq!(disk.0.lock().unwrap().reads, 3 + 2 * bytes.div_ceil(ss));
        disk.0.lock().unwrap().image[end - 1] ^= 0xff;
        assert!(matches!(read_partitions(&mut disk, capacity), Err(FsError::InvalidPath)));
        disk.0.lock().unwrap().fail_read = Some((BACKUP_TABLE * ss / 512) as u64);
        assert!(matches!(read_partitions(&mut disk, capacity), Err(FsError::IoError)));
        assert_eq!(disk.0.lock().unwrap().writes, 0);
    }
}

#[test]
fn gpt_rejects_mismatched_disk_guid_and_identical_corrupt_arrays() {
    let mut disk = gpt_disk(512, &[]);
    {
        let mut state = disk.0.lock().unwrap();
        let header = header_at(&mut state.image, 512, BACKUP_HEADER);
        header[56] ^= 1;
        seal_header(header);
    }
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));
    assert_eq!(disk.0.lock().unwrap().reads, 3);
    let mut disk = gpt_disk(512, &[(0, 100, 110)]);
    for lba in [PRIMARY_TABLE, BACKUP_TABLE] {
        disk.0.lock().unwrap().image[lba * 512 + 56] ^= 1;
    }
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));
}

#[test]
fn gpt_entries_spanning_blocks_are_fully_compared() {
    let mut disk = gpt_disk(512, &[(8, 123, 125)]);
    {
        let image = &mut disk.0.lock().unwrap().image;
        let sum = crc32(&image[PRIMARY_TABLE * 512..][..16384]);
        for lba in [PRIMARY_HEADER, BACKUP_HEADER] {
            let header = header_at(image, 512, lba);
            put32(header, 80, 16);
            put32(header, 84, 1024);
            put32(header, 88, sum);
            seal_header(header);
        }
    }
    let parts = read_partitions(&mut disk, GPT_BLOCKS as u64).unwrap();
    assert_eq!((parts[0].index, parts[0].start_lba), (2, 123));
    disk.0.lock().unwrap().image[BACKUP_TABLE * 512 + 2047] ^= 1;
    assert!(matches!(read_partitions(&mut disk, GPT_BLOCKS as u64), Err(FsError::InvalidPath)));
}

#[test]
fn image_gpt_on_larger_usb_keeps_backup_at_header_declared_lba() {
    let mut disk = gpt_disk(512, &[(0, FIRST_USABLE, 100), (1, 120, 130)]);
    // A dd-written image can occupy only the beginning of a larger stick.
    // No read should use the physical end in place of alternate_lba.
    let parts = read_partitions(&mut disk, 7_864_320).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!((parts[0].start_lba, parts[0].sectors), (FIRST_USABLE, 34));
    assert_eq!((parts[1].start_lba, parts[1].sectors), (120, 11));
}
