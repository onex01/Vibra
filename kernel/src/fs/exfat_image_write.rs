//! Host-image experiments: replace, create or recover an interrupted create.
//! No kernel caller.

#[path = "exfat_image_recover.rs"]
mod recovery;
pub(crate) use recovery::{recover_create, RecoveryError, RecoveryOutcome};

use super::{rd_u16, rd_u32, rd_u64, ExfatBoot, EXFAT_NAME};
use crate::fs::disk::DiskIo;
use crate::fs::vfs::FsError;
use crate::fs::write_contract::{
    MountAccess, OpenError, PublishFailure, StepError, WriteSession, WriteSupport,
};
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

const SECTOR: usize = 512;
const MAX_CLUSTERS: u32 = 65_536;
const MAX_CLUSTER_SECTORS: u32 = 64;
const MAX_FILE_BYTES: usize = 128 * 1024;
const DIRTY: u8 = 2;

type Sector = [u8; SECTOR];

#[derive(Debug, PartialEq)]
pub(crate) enum ImageWriteError {
    Rejected(FsError),
    Publication(PublishFailure<FsError>),
}

struct Plan {
    boot_sector: Sector,
    allocation_change: bool,
    hidden: Vec<(u64, Sector)>,
    payload_sectors: usize,
    publish: Vec<(u64, Sector)>,
}

/// `disk` must exclusively own the image. `capacity` is its length in 512-byte
/// sectors, from the same open image. Never automatically retry a publication
/// error: inspect the image and the dirty state first.
pub(crate) fn replace(
    disk: &mut dyn DiskIo,
    capacity: u64,
    access: MountAccess,
    name: &str,
    data: &[u8],
) -> Result<(), ImageWriteError> {
    write_image(disk, access, |disk| {
        plan_replace(disk, capacity, name, data)
    })
}

/// Same exclusive image contract as `replace`. An error after dirty was
/// attempted requires offline inspection; do not retry or clear dirty here.
pub(crate) fn create(
    disk: &mut dyn DiskIo,
    capacity: u64,
    access: MountAccess,
    name: &str,
    data: &[u8],
) -> Result<(), ImageWriteError> {
    write_image(disk, access, |disk| plan_create(disk, capacity, name, data))
}

fn write_image(
    disk: &mut dyn DiskIo,
    access: MountAccess,
    prepare: impl FnOnce(&mut dyn DiskIo) -> Result<Plan, FsError>,
) -> Result<(), ImageWriteError> {
    let mut session = WriteSession::open(
        if disk.is_read_only() {
            MountAccess::ReadOnly
        } else {
            access
        },
        if disk.sector_size() == SECTOR {
            WriteSupport::Staged
        } else {
            WriteSupport::Unsupported
        },
    )
    .map_err(|e| {
        ImageWriteError::Rejected(match e {
            OpenError::ReadOnly => FsError::ReadOnly,
            OpenError::Unsupported => FsError::NotSupported,
        })
    })?;

    let mut plan = match session.mutate(|| prepare(disk)) {
        Ok(plan) => plan,
        Err(StepError::Backend(e)) => {
            session
                .abort(|| Ok::<_, FsError>(()))
                .expect("fresh session");
            return Err(ImageWriteError::Rejected(e));
        }
        Err(StepError::InvalidState(_)) => unreachable!("fresh session"),
    };

    // Staging lives in RAM. This initial flush probes barrier support before
    // the first write; the following flushes order the on-image changes.
    match session.flush(|| disk.flush()) {
        Ok(()) => (),
        Err(StepError::Backend(e)) => {
            session
                .abort(|| Ok::<_, FsError>(()))
                .expect("unpublished RAM staging");
            return Err(ImageWriteError::Rejected(e));
        }
        Err(StepError::InvalidState(_)) => unreachable!("one initial flush after staging"),
    }

    let result = session.commit(|| {
        plan.boot_sector[106] = DIRTY;
        if plan.allocation_change {
            // Invalidate the advisory count before changing the bitmap, even
            // when publication later fails. The backup count may be stale.
            plan.boot_sector[112] = 0xff;
        }
        write_sector(disk, 0, &plan.boot_sector).map_err(PublishFailure::Unpublished)?;

        for (lba, sector) in &plan.hidden {
            write_sector(disk, *lba, sector).map_err(PublishFailure::Unpublished)?;
        }

        // Bound the unflushed part to one sector. A failed write or barrier
        // can leave a durable prefix, even if the failing sector is unchanged.
        for (lba, sector) in &plan.publish {
            write_sector(disk, *lba, sector).map_err(PublishFailure::Unknown)?;
        }

        plan.boot_sector[106] = 0;
        write_sector(disk, 0, &plan.boot_sector).map_err(PublishFailure::Published)
    });
    match result {
        Ok(()) => Ok(()),
        Err(StepError::Backend(e)) => {
            if matches!(e, PublishFailure::Unpublished(_)) {
                // Discard RAM only. On-image bookkeeping may need offline
                // repair. Do not write anything after an I/O failure.
                session
                    .abort(|| Ok::<_, FsError>(()))
                    .expect("unpublished RAM staging");
            }
            Err(ImageWriteError::Publication(e))
        }
        Err(StepError::InvalidState(_)) => unreachable!("one commit after flushing"),
    }
}

fn write_sector(disk: &mut dyn DiskIo, lba: u64, sector: &Sector) -> Result<(), FsError> {
    disk.write(lba, sector).and_then(|()| disk.flush())
}

fn sector(disk: &mut dyn DiskIo, lba: u64) -> Result<Sector, FsError> {
    let mut s = [0; SECTOR];
    disk.read(lba, &mut s)?;
    Ok(s)
}

fn require(supported: bool) -> Result<(), FsError> {
    if supported {
        Ok(())
    } else {
        Err(FsError::NotSupported)
    }
}

fn boot_geometry(disk: &mut dyn DiskIo, capacity: u64) -> Result<(ExfatBoot, Sector), FsError> {
    require(capacity >= 24)?;
    let main = sector(disk, 0)?;
    require(&main[3..11] == EXFAT_NAME && main[11..64].iter().all(|&b| b == 0))?;
    require(rd_u64(&main, 64) == 0 && rd_u64(&main, 72) == capacity)?;
    require(rd_u16(&main, 104) == 0x0100 && rd_u16(&main, 106) == 0)?;
    require(
        main[108] == 9
            && main[109] < 32
            && (1u32 << main[109]) <= MAX_CLUSTER_SECTORS
            && main[110] == 1,
    )?;
    require(main[112] <= 100 || main[112] == 0xff)?;
    require(main[113..120].iter().all(|&b| b == 0) && rd_u16(&main, 510) == 0xaa55)?;
    require((1..=MAX_CLUSTERS).contains(&rd_u32(&main, 92)))?;
    let boot = ExfatBoot::parse(&main)?;
    let fat_end = u64::from(boot.fat_offset) + u64::from(boot.fat_length);
    let heap = u64::from(boot.cluster_heap_offset);
    require(boot.fat_offset >= 24 && fat_end <= heap)?;
    require((u64::from(boot.cluster_count) + 2) * 4 <= u64::from(boot.fat_length) * SECTOR as u64)?;
    require(
        heap + u64::from(boot.cluster_count) * u64::from(boot.sectors_per_cluster) <= capacity,
    )?;

    // Compare both boot regions; PercentInUse is allowed to be stale in the
    // backup. Only the main VolumeFlags and PercentInUse may change.
    let mut checksum = 0u32;
    for lba in 0..11 {
        let s = if lba == 0 { main } else { sector(disk, lba)? };
        let mut backup = sector(disk, 12 + lba)?;
        if lba == 0 {
            backup[112] = main[112];
        }
        require(s == backup)?;
        if (1..=8).contains(&lba) {
            require(rd_u32(&s, 508) == 0xaa55_0000)?;
        }
        for (offset, byte) in s.into_iter().enumerate() {
            if lba != 0 || !matches!(offset, 106 | 107 | 112) {
                checksum = checksum.rotate_right(1).wrapping_add(u32::from(byte));
            }
        }
    }
    let checksums = sector(disk, 11)?;
    require(checksums == sector(disk, 23)?)?;
    require(checksums.chunks_exact(4).all(|c| rd_u32(c, 0) == checksum))?;
    Ok((boot, main))
}

struct Volume<'a> {
    disk: &'a mut dyn DiskIo,
    boot: ExfatBoot,
    claimed: Vec<bool>,
}

impl Volume<'_> {
    fn claim(&mut self, cluster: u32) -> Result<u64, FsError> {
        require((2..self.boot.cluster_count + 2).contains(&cluster))?;
        let used = &mut self.claimed[(cluster - 2) as usize];
        require(!*used)?;
        *used = true;
        Ok(self.boot.cluster_lba(cluster))
    }

    fn fat(&mut self, cluster: u32) -> Result<u32, FsError> {
        // Callers bound the cluster number, and the boot check bounds the FAT.
        let (lba, offset) = fat_location(self.boot, cluster);
        Ok(rd_u32(&sector(self.disk, lba)?, offset))
    }

    fn system_file(&mut self, mut cluster: u32, len: usize) -> Result<SystemFile, FsError> {
        let mut bytes = vec![0; len];
        let mut lbas = Vec::new();
        let cluster_size = self.boot.cluster_size() as usize;
        let count = len.div_ceil(cluster_size);
        for (index, chunk) in bytes.chunks_mut(cluster_size).enumerate() {
            if crate::poll_cancel() {
                return Err(FsError::Cancelled);
            }
            let lba = self.claim(cluster)?;
            for (i, block) in chunk.chunks_mut(SECTOR).enumerate() {
                let block_lba = lba + i as u64;
                let s = sector(self.disk, block_lba)?;
                block.copy_from_slice(&s[..block.len()]);
                lbas.push(block_lba);
            }
            cluster = self.fat(cluster)?;
            if index + 1 == count {
                require(cluster == u32::MAX)?;
            }
        }
        Ok(SystemFile { bytes, lbas })
    }

    fn file_clusters(
        &mut self,
        mut cluster: u32,
        size: usize,
        no_fat_chain: bool,
    ) -> Result<Vec<u64>, FsError> {
        let count = size.div_ceil(self.boot.cluster_size() as usize);
        let mut lbas = Vec::with_capacity(count);
        for i in 0..count {
            if crate::poll_cancel() {
                return Err(FsError::Cancelled);
            }
            lbas.push(self.claim(cluster)?);
            let next = self.fat(cluster)?;
            if no_fat_chain {
                // Retain the conservative admission rule for unused FAT slots.
                require(matches!(next, 0 | u32::MAX))?;
                cluster += 1;
            } else if i + 1 == count {
                require(next == u32::MAX)?;
            } else {
                // The next claim rejects out-of-range values, early EOC,
                // loops and reuse of another stream's cluster.
                cluster = next;
            }
        }
        Ok(lbas)
    }
}

fn fat_location(boot: ExfatBoot, cluster: u32) -> (u64, usize) {
    let offset = u64::from(cluster) * 4;
    (
        u64::from(boot.fat_offset) + offset / SECTOR as u64,
        (offset % SECTOR as u64) as usize,
    )
}

struct SystemFile {
    bytes: Vec<u8>,
    lbas: Vec<u64>,
}

fn usable_name(name: &[u8]) -> bool {
    (1..=15).contains(&name.len())
        && name.last() != Some(&b'.')
        && name
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn validate_upcase(table: &[u8]) -> Result<(), FsError> {
    // Decode the compressed table sufficiently to prove its complete shape
    // and ASCII folding. Other Unicode names are outside this write subset.
    let mut code = 0u32;
    let mut entries = table.chunks_exact(2).map(|word| rd_u16(word, 0));
    while let Some(entry) = entries.next() {
        if entry == u16::MAX && code < u16::MAX as u32 {
            let count = u32::from(entries.next().ok_or(FsError::NotSupported)?);
            require(count > 0 && code + count <= 65_536)?;
            require(!(code < 123 && code + count > 97))?;
            code += count;
        } else {
            require(code < 65_536)?;
            if code < 128 {
                require(entry == u16::from((code as u8).to_ascii_uppercase()))?;
            }
            code += 1;
        }
    }
    require(code == 65_536)
}

fn file_name(set: &[u8]) -> Result<Vec<u8>, FsError> {
    require(set.len() == 96 && set[1] == 2 && set[32] == 0xc0 && set[64] == 0xc1)?;
    require(entry_checksum(set) == rd_u16(set, 2))?;
    let count = usize::from(set[35]);
    require((1..=15).contains(&count) && set[65] == 0)?;
    let mut name = Vec::with_capacity(count);
    for (i, unit) in set[66..].chunks_exact(2).enumerate() {
        let c = rd_u16(unit, 0);
        if i < count {
            require(c < 128)?;
            name.push(c as u8);
        } else {
            require(c == 0)?;
        }
    }
    require(usable_name(&name) && name_hash(&name) == rd_u16(set, 36))?;
    Ok(name)
}

fn entry_checksum(set: &[u8]) -> u16 {
    set.iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 2 | 3))
        .map(|(_, &byte)| byte)
        .fold(0u16, checksum_byte)
}

fn name_hash(name: &[u8]) -> u16 {
    name.iter()
        .flat_map(|c| u16::from(c.to_ascii_uppercase()).to_le_bytes())
        .fold(0u16, checksum_byte)
}

fn checksum_byte(sum: u16, byte: u8) -> u16 {
    sum.rotate_right(1).wrapping_add(u16::from(byte))
}

struct RootFile {
    attributes: u16,
    size: usize,
    clusters: Vec<u64>,
}

struct CheckedVolume<'a> {
    volume: Volume<'a>,
    boot_sector: Sector,
    root: SystemFile,
    end: usize,
    bitmap: SystemFile,
    target: Option<RootFile>,
}

fn validate<'a>(
    disk: &'a mut dyn DiskIo,
    capacity: u64,
    name: &[u8],
    len: usize,
) -> Result<CheckedVolume<'a>, FsError> {
    require(usable_name(name) && (1..=MAX_FILE_BYTES).contains(&len))?;
    let (boot, boot_sector) = boot_geometry(disk, capacity)?;
    let mut volume = Volume {
        disk,
        boot,
        claimed: vec![false; boot.cluster_count as usize],
    };
    let root = volume.system_file(boot.root_cluster, boot.cluster_size() as usize)?;
    let bitmap_len = (boot.cluster_count as usize).div_ceil(8);

    let (mut bitmap, mut upcase, mut label) = (None, false, false);
    let mut target = None;
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut entries = root.bytes.chunks_exact(32).enumerate();
    let end = loop {
        let (index, entry) = entries.next().ok_or(FsError::NotSupported)?;
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        match entry[0] {
            0 => break index * 32,
            1..=0x7f => {} // Not in use.
            0x81 => {
                require(bitmap.is_none() && entry[1..20].iter().all(|&b| b == 0))?;
                require(rd_u64(entry, 24) == bitmap_len as u64)?;
                bitmap = Some(volume.system_file(rd_u32(entry, 20), bitmap_len)?);
            }
            0x82 => {
                let size = rd_u64(entry, 24);
                require(!upcase && (2..=131_072).contains(&size) && size % 2 == 0)?;
                let table = volume.system_file(rd_u32(entry, 20), size as usize)?;
                let checksum = table.bytes.iter().fold(0u32, |sum, &byte| {
                    sum.rotate_right(1).wrapping_add(u32::from(byte))
                });
                require(checksum == rd_u32(entry, 4))?;
                validate_upcase(&table.bytes)?;
                upcase = true;
            }
            0x83 => {
                require(!label && entry[1] <= 11)?;
                label = true;
            }
            0x85 => {
                let mut set = [0; 96];
                set[..32].copy_from_slice(entry);
                for slot in set[32..].chunks_exact_mut(32) {
                    slot.copy_from_slice(entries.next().ok_or(FsError::NotSupported)?.1);
                }
                let file = file_name(&set)?;
                require(!names.iter().any(|n| n.eq_ignore_ascii_case(&file)))?;
                let attributes = rd_u16(entry, 4);
                require(attributes & !0x27 == 0)?; // Ordinary files only; no directories.
                let size = rd_u64(&set, 56);
                require((1..=MAX_FILE_BYTES as u64).contains(&size) && rd_u64(&set, 40) == size)?;
                require(matches!(set[33], 1 | 3))?; // AllocationPossible, optionally NoFatChain.
                let clusters =
                    volume.file_clusters(rd_u32(&set, 52), size as usize, set[33] == 3)?;
                if file.eq_ignore_ascii_case(name) {
                    target = Some(RootFile {
                        attributes,
                        size: size as usize,
                        clusters,
                    });
                }
                names.push(file);
            }
            _ => return Err(FsError::NotSupported),
        }
    };
    require(upcase)?;
    let bitmap = bitmap.ok_or(FsError::NotSupported)?;
    // Because this root cannot contain subdirectories or other entry types,
    // an exact match excludes orphaned allocations and references to free data.
    for (i, &used) in volume.claimed.iter().enumerate() {
        if i % 1024 == 0 && crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        require(used == (bitmap.bytes[i / 8] & (1 << (i % 8)) != 0))?;
    }
    Ok(CheckedVolume {
        volume,
        boot_sector,
        root,
        end,
        bitmap,
        target,
    })
}

fn plan_replace(
    disk: &mut dyn DiskIo,
    capacity: u64,
    name: &str,
    data: &[u8],
) -> Result<Plan, FsError> {
    let CheckedVolume {
        volume,
        boot_sector,
        target,
        ..
    } = validate(disk, capacity, name.as_bytes(), data.len())?;
    let target = target.ok_or(FsError::NotFound)?;
    if target.attributes & 1 != 0 {
        return Err(FsError::PermissionDenied);
    }
    require(target.size == data.len())?;
    let mut publish = Vec::with_capacity(data.len().div_ceil(SECTOR));
    let blocks = cluster_sectors(volume.boot, target.clusters);
    for (lba, chunk) in blocks.zip(data.chunks(SECTOR)) {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let mut bytes = if chunk.len() < SECTOR {
            // Preserve bytes after EOF, even when a transport needs a full sector.
            sector(volume.disk, lba)?
        } else {
            [0; SECTOR]
        };
        bytes[..chunk.len()].copy_from_slice(chunk);
        publish.push((lba, bytes));
    }
    Ok(Plan {
        boot_sector,
        allocation_change: false,
        hidden: Vec::new(),
        payload_sectors: 0,
        publish,
    })
}

fn cluster_sectors(
    boot: ExfatBoot,
    starts: impl IntoIterator<Item = u64>,
) -> impl Iterator<Item = u64> {
    starts
        .into_iter()
        .flat_map(move |start| start..start + u64::from(boot.sectors_per_cluster))
}

fn entry_set(name: &[u8], first: u32, len: usize) -> [u8; 96] {
    let mut set = [0; 96];
    set[0] = 0x85;
    set[1] = 2;
    set[4] = 0x20; // Archive.
    for offset in [8, 12, 16] {
        // The host experiment has no clock input: 2026-01-01 00:00:00 UTC.
        set[offset..offset + 4].copy_from_slice(&0x5c21_0000u32.to_le_bytes());
    }
    set[22..25].fill(0x80);
    set[32] = 0xc0;
    set[33] = 1; // AllocationPossible; follow the FAT, even for adjacent clusters.
    set[35] = name.len() as u8;
    set[36..38].copy_from_slice(&name_hash(name).to_le_bytes());
    set[40..48].copy_from_slice(&(len as u64).to_le_bytes());
    set[52..56].copy_from_slice(&first.to_le_bytes());
    set[56..64].copy_from_slice(&(len as u64).to_le_bytes());
    set[64] = 0xc1;
    for (i, &byte) in name.iter().enumerate() {
        set[66 + i * 2] = byte;
    }
    let checksum = entry_checksum(&set);
    set[2..4].copy_from_slice(&checksum.to_le_bytes());
    set
}

fn plan_create(
    disk: &mut dyn DiskIo,
    capacity: u64,
    name: &str,
    data: &[u8],
) -> Result<Plan, FsError> {
    let CheckedVolume {
        mut volume,
        boot_sector,
        mut root,
        end,
        bitmap,
        target,
    } = validate(disk, capacity, name.as_bytes(), data.len())?;
    if target.is_some() {
        return Err(FsError::AlreadyExists);
    }
    // Append only. Keep an all-zero end marker after the new set, and do not
    // expose ambiguous bytes hidden behind the old marker on publication.
    if end + 128 > root.bytes.len() {
        return Err(FsError::DiskFull);
    }
    require(root.bytes[end..].iter().all(|&byte| byte == 0))?;

    let boot = volume.boot;
    let count = data.len().div_ceil(boot.cluster_size() as usize);
    let mut clusters = Vec::with_capacity(count);
    for cluster in 2..boot.cluster_count + 2 {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        if !volume.claimed[(cluster - 2) as usize] && matches!(volume.fat(cluster)?, 0 | u32::MAX) {
            clusters.push(cluster);
            if clusters.len() == count {
                break;
            }
        }
    }
    if clusters.len() != count {
        return Err(FsError::DiskFull);
    }

    // Zero all new cluster slack as well, including sectors beyond EOF.
    let starts = clusters.iter().map(|&cluster| boot.cluster_lba(cluster));
    let mut hidden = Vec::new();
    for (i, lba) in cluster_sectors(boot, starts).enumerate() {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let start = (i * SECTOR).min(data.len());
        let chunk = &data[start..(start + SECTOR).min(data.len())];
        let mut bytes = [0; SECTOR];
        bytes[..chunk.len()].copy_from_slice(chunk);
        hidden.push((lba, bytes));
    }

    // Merge entries per sector so the only unflushed change is one sector,
    // and unrelated entries (including FAT links of live files) stay intact.
    let mut fat = BTreeMap::new();
    let mut allocation = BTreeMap::new();
    for (i, &cluster) in clusters.iter().enumerate() {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let (lba, offset) = fat_location(boot, cluster);
        let next = clusters.get(i + 1).copied().unwrap_or(u32::MAX);
        edit_sector(volume.disk, &mut fat, lba)?[offset..offset + 4]
            .copy_from_slice(&next.to_le_bytes());
        let bit = (cluster - 2) as usize;
        let byte = bit / 8;
        edit_sector(volume.disk, &mut allocation, bitmap.lbas[byte / SECTOR])?[byte % SECTOR] |=
            1 << (bit % 8);
    }
    let payload_sectors = hidden.len();
    // Reverse recovery must leave bitmap clear before restoring FAT links.
    hidden.extend(fat);
    hidden.extend(allocation);

    // Keep EntryType at zero: neither the unpublished primary nor the
    // secondary entries behind the original end marker are visible yet.
    let set = entry_set(name.as_bytes(), clusters[0], data.len());
    root.bytes[end + 1..end + set.len()].copy_from_slice(&set[1..]);
    for index in end / SECTOR..=(end + set.len() - 1) / SECTOR {
        let offset = index * SECTOR;
        hidden.push((
            root.lbas[index],
            root.bytes[offset..offset + SECTOR].try_into().unwrap(),
        ));
    }
    // After those barriers, the publishing sector differs by exactly one
    // byte. Any subset of old/new bytes either hides the entire set or
    // exposes the complete set with its final checksum and durable data.
    root.bytes[end] = set[0];
    let index = end / SECTOR;
    let offset = index * SECTOR;
    Ok(Plan {
        boot_sector,
        allocation_change: true,
        hidden,
        payload_sectors,
        publish: vec![(
            root.lbas[index],
            root.bytes[offset..offset + SECTOR].try_into().unwrap(),
        )],
    })
}

fn edit_sector<'a>(
    disk: &mut dyn DiskIo,
    sectors: &'a mut BTreeMap<u64, Sector>,
    lba: u64,
) -> Result<&'a mut Sector, FsError> {
    use alloc::collections::btree_map::Entry;
    Ok(match sectors.entry(lba) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(e) => e.insert(sector(disk, lba)?),
    })
}
