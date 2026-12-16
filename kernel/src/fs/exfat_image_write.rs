//! Host-image experiment: replace the contents of a small existing root file.
//! No allocation or namespace change. A failure can leave a mix of old and
//! new data across or within sectors; no allocation metadata needs recovery.

use super::{rd_u16, rd_u32, rd_u64, ExfatBoot, EXFAT_NAME};
use crate::fs::disk::DiskIo;
use crate::fs::vfs::FsError;
use crate::fs::write_contract::{
    MountAccess, OpenError, PublishFailure, StepError, WriteSession, WriteSupport,
};
use alloc::vec;
use alloc::vec::Vec;

const SECTOR: usize = 512;
const MAX_CLUSTERS: u32 = 65_536;
const MAX_CLUSTER_SECTORS: u32 = 64;
const MAX_FILE_BYTES: usize = 128 * 1024;
const DIRTY: u8 = 2;

type Sector = [u8; SECTOR];

#[derive(Debug, PartialEq)]
pub(crate) enum ReplaceError {
    Rejected(FsError),
    Publication(PublishFailure<FsError>),
}

struct Plan {
    boot_sector: Sector,
    payload: Vec<(u64, Sector)>,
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
) -> Result<(), ReplaceError> {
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
        ReplaceError::Rejected(match e {
            OpenError::ReadOnly => FsError::ReadOnly,
            OpenError::Unsupported => FsError::NotSupported,
        })
    })?;

    let checked = validate(disk, capacity, name, data.len());
    let mut plan = match checked {
        Ok(plan) => plan,
        Err(e) => {
            session
                .abort(|| Ok::<_, FsError>(()))
                .expect("fresh session");
            return Err(ReplaceError::Rejected(e));
        }
    };

    session
        .mutate(|| {
            for ((_, sector), chunk) in plan.payload.iter_mut().zip(data.chunks(SECTOR)) {
                sector[..chunk.len()].copy_from_slice(chunk);
            }
            Ok::<_, FsError>(())
        })
        .expect("fresh session");

    // Staging lives in RAM. This initial flush probes barrier support before
    // the first write; the following flushes order the on-image changes.
    match session.flush(|| disk.flush()) {
        Ok(()) => (),
        Err(StepError::Backend(e)) => {
            session
                .abort(|| Ok::<_, FsError>(()))
                .expect("unpublished RAM staging");
            return Err(ReplaceError::Rejected(e));
        }
        Err(StepError::InvalidState(_)) => unreachable!("one initial flush after staging"),
    }

    let result = session.commit(|| {
        plan.boot_sector[106] = DIRTY;
        disk.write(0, &plan.boot_sector)
            .and_then(|()| disk.flush())
            .map_err(PublishFailure::Unpublished)?;

        // Bound the unflushed part to one sector. A failed write or barrier
        // can leave a durable prefix, even if the failing sector is unchanged.
        for (lba, sector) in &plan.payload {
            disk.write(*lba, sector)
                .and_then(|()| disk.flush())
                .map_err(PublishFailure::Unknown)?;
        }

        plan.boot_sector[106] = 0;
        disk.write(0, &plan.boot_sector)
            .and_then(|()| disk.flush())
            .map_err(PublishFailure::Published)
    });
    match result {
        Ok(()) => Ok(()),
        Err(StepError::Backend(e)) => {
            if matches!(e, PublishFailure::Unpublished(_)) {
                // Discard RAM only. Do not try to clear a possibly persisted
                // dirty flag after an I/O failure.
                session
                    .abort(|| Ok::<_, FsError>(()))
                    .expect("unpublished RAM staging");
            }
            Err(ReplaceError::Publication(e))
        }
        Err(StepError::InvalidState(_)) => unreachable!("one commit after flushing"),
    }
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
    // backup. Only the main VolumeFlags field is ever changed by this writer.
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
        // Called only after claim(), and the boot check bounds the FAT.
        let offset = u64::from(cluster) * 4;
        let s = sector(
            self.disk,
            u64::from(self.boot.fat_offset) + offset / SECTOR as u64,
        )?;
        Ok(rd_u32(&s, (offset % SECTOR as u64) as usize))
    }

    fn system_file(&mut self, mut cluster: u32, len: usize) -> Result<Vec<u8>, FsError> {
        let mut out = vec![0; len];
        let cluster_size = self.boot.cluster_size() as usize;
        let count = len.div_ceil(cluster_size);
        for (index, chunk) in out.chunks_mut(cluster_size).enumerate() {
            if crate::poll_cancel() {
                return Err(FsError::Cancelled);
            }
            let lba = self.claim(cluster)?;
            for (i, block) in chunk.chunks_mut(SECTOR).enumerate() {
                let s = sector(self.disk, lba + i as u64)?;
                block.copy_from_slice(&s[..block.len()]);
            }
            cluster = self.fat(cluster)?;
            if index + 1 == count {
                require(cluster == u32::MAX)?;
            }
        }
        Ok(out)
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
    let checksum = set
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 2 | 3))
        .fold(0u16, |sum, (_, &byte)| {
            sum.rotate_right(1).wrapping_add(u16::from(byte))
        });
    require(checksum == rd_u16(set, 2))?;
    let count = usize::from(set[35]);
    require((1..=15).contains(&count) && set[65] == 0)?;
    let mut name = Vec::with_capacity(count);
    let mut hash = 0u16;
    for (i, unit) in set[66..].chunks_exact(2).enumerate() {
        let c = rd_u16(unit, 0);
        if i < count {
            require(c < 128)?;
            name.push(c as u8);
            let folded = u16::from((c as u8).to_ascii_uppercase());
            for byte in folded.to_le_bytes() {
                hash = hash.rotate_right(1).wrapping_add(u16::from(byte));
            }
        } else {
            require(c == 0)?;
        }
    }
    require(usable_name(&name) && hash == rd_u16(set, 36))?;
    Ok(name)
}

fn validate(disk: &mut dyn DiskIo, capacity: u64, name: &str, len: usize) -> Result<Plan, FsError> {
    require(usable_name(name.as_bytes()) && (1..=MAX_FILE_BYTES).contains(&len))?;
    let (boot, boot_sector) = boot_geometry(disk, capacity)?;
    let mut volume = Volume {
        disk,
        boot,
        claimed: vec![false; boot.cluster_count as usize],
    };
    let root = volume.system_file(boot.root_cluster, boot.cluster_size() as usize)?;
    let bitmap_len = (boot.cluster_count as usize).div_ceil(8);

    let (mut bitmap, mut upcase, mut label) = (None, false, false);
    let (mut end, mut target) = (false, None);
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut entries = root.chunks_exact(32);
    while let Some(entry) = entries.next() {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        match entry[0] {
            0 => {
                end = true;
                break;
            }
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
                let checksum = table.iter().fold(0u32, |sum, &byte| {
                    sum.rotate_right(1).wrapping_add(u32::from(byte))
                });
                require(checksum == rd_u32(entry, 4))?;
                validate_upcase(&table)?;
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
                    slot.copy_from_slice(entries.next().ok_or(FsError::NotSupported)?);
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
                if file.eq_ignore_ascii_case(name.as_bytes()) {
                    if attributes & 1 != 0 {
                        return Err(FsError::PermissionDenied);
                    }
                    require(size == len as u64)?;
                    target = Some(clusters);
                }
                names.push(file);
            }
            _ => return Err(FsError::NotSupported),
        }
    }
    require(end && upcase)?;
    let bitmap = bitmap.ok_or(FsError::NotSupported)?;
    // Because this root cannot contain subdirectories or other entry types,
    // an exact match excludes orphaned allocations and references to free data.
    for (i, &used) in volume.claimed.iter().enumerate() {
        if i % 1024 == 0 && crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        require(used == (bitmap[i / 8] & (1 << (i % 8)) != 0))?;
    }
    let clusters = target.ok_or(FsError::NotFound)?;
    let count = len.div_ceil(SECTOR);
    let mut payload = Vec::with_capacity(count);
    for lba in clusters
        .into_iter()
        .flat_map(|start| start..start + u64::from(boot.sectors_per_cluster))
        .take(count)
    {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let bytes = if payload.len() + 1 == count && len % SECTOR != 0 {
            // Preserve bytes after EOF, even when a transport needs a full sector.
            sector(volume.disk, lba)?
        } else {
            [0; SECTOR]
        };
        payload.push((lba, bytes));
    }
    Ok(Plan {
        boot_sector,
        payload,
    })
}
