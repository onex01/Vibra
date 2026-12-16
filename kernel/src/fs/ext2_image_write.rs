//! Test-only replacement on an exclusive, disposable whole-volume image.
//! Admission is intentionally independent of the permissive ext reader.

use super::{u16_at, u32_at, EXT_MAGIC, S_IFDIR, S_IFMT, S_IFREG};
use crate::fs::disk::DiskIo;
use crate::fs::vfs::FsError;
use crate::fs::write_contract::{
    MountAccess, OpenError, PublishFailure, StepError, WriteSession, WriteSupport,
};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

const SECTOR: usize = 512;
const BLOCK: usize = 1024;
const SUPER_LBA: u64 = 2;
const VALID: u8 = 1;
const STATE: usize = 58;
const INODE: usize = 128;
const ROOT: u32 = 2;
const FIRST_INODE: u32 = 11;

#[derive(Debug, PartialEq)]
pub(crate) enum ReplaceError {
    Rejected(FsError),
    Publication(PublishFailure<FsError>),
}

/// The caller must exclusively own a disposable image of exactly `bytes`
/// bytes. Never retry an I/O failure without inspecting the resulting image.
pub(crate) fn replace(
    disk: &mut dyn DiskIo,
    bytes: u64,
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

    let staged = session.mutate(|| {
        let (mut sb, block) = validate(disk, bytes, name, data.len())?;
        let lba = u64::from(block) * 2;
        let mut payload = [0; SECTOR];
        disk.read(lba, &mut payload)?;
        payload[..data.len()].copy_from_slice(data);
        sb[STATE] = 0;
        Ok::<_, FsError>((sb, lba, payload))
    });
    let (mut sb, lba, payload) = match staged {
        Ok(plan) => plan,
        Err(StepError::Backend(e)) => {
            discard(&mut session);
            return Err(ReplaceError::Rejected(e));
        }
        Err(StepError::InvalidState(_)) => unreachable!(),
    };

    // Probe the barrier before the first write. Only the s_state byte in
    // the primary superblock sector changes; there are no backup groups.
    if let Err(e) = session.flush(|| disk.flush()) {
        discard(&mut session);
        return match e {
            StepError::Backend(e) => Err(ReplaceError::Rejected(e)),
            StepError::InvalidState(_) => unreachable!(),
        };
    }
    match session.commit(|| {
        write_and_flush(disk, SUPER_LBA, &sb).map_err(PublishFailure::Unpublished)?;
        write_and_flush(disk, lba, &payload).map_err(PublishFailure::Unknown)?;
        sb[STATE] = VALID;
        write_and_flush(disk, SUPER_LBA, &sb).map_err(PublishFailure::Published)
    }) {
        Ok(()) => Ok(()),
        Err(StepError::Backend(e)) => {
            if matches!(e, PublishFailure::Unpublished(_)) {
                discard(&mut session); // Only RAM, never clear s_state on error.
            }
            Err(ReplaceError::Publication(e))
        }
        Err(StepError::InvalidState(_)) => unreachable!(),
    }
}

fn discard(session: &mut WriteSession) {
    session
        .abort(|| Ok::<_, FsError>(()))
        .expect("RAM staging can be discarded");
}

fn write_and_flush(disk: &mut dyn DiskIo, lba: u64, buf: &[u8; SECTOR]) -> Result<(), FsError> {
    disk.write(lba, buf)?;
    disk.flush()
}

fn require(ok: bool) -> Result<(), FsError> {
    if ok {
        Ok(())
    } else {
        Err(FsError::NotSupported)
    }
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

fn bit(bitmap: &[u8; BLOCK], index: u32) -> bool {
    bitmap[index as usize / 8] & (1 << (index % 8)) != 0
}

fn read_block(disk: &mut dyn DiskIo, block: u32) -> Result<[u8; BLOCK], FsError> {
    let mut buf = [0; BLOCK];
    disk.read(u64::from(block) * 2, &mut buf)?;
    Ok(buf)
}

fn claim(owned: &mut BTreeSet<u32>, blocks: u32, block: u32) -> Result<(), FsError> {
    require(block > 0 && block < blocks && owned.insert(block))
}

struct Inode {
    directory: bool,
    mode: u16,
    links: u16,
    size: usize,
    blocks: Vec<u32>,
}

fn parse_inode(raw: &[u8], total: u32, owned: &mut BTreeSet<u32>) -> Result<Inode, FsError> {
    let mode = u16_at(raw, 0);
    let directory = mode & S_IFMT == S_IFDIR;
    require(directory || mode & S_IFMT == S_IFREG)?;
    // No deletion, inode flags, ACLs, high size, fragments, or OS extensions.
    require(u32_at(raw, 20) == 0 && zero(&raw[32..40]) && zero(&raw[104..128]))?;
    let size = u32_at(raw, 4) as usize;
    let count = if directory {
        require(size != 0 && size <= 12 * BLOCK && size % BLOCK == 0)?;
        size / BLOCK
    } else {
        require((1..=SECTOR).contains(&size))?;
        1
    };
    require(u32_at(raw, 28) as usize == count * 2 && zero(&raw[40 + count * 4..100]))?;
    let mut blocks = Vec::with_capacity(count);
    for pos in 0..count {
        let block = u32_at(raw, 40 + pos * 4);
        claim(owned, total, block)?;
        blocks.push(block);
    }
    Ok(Inode {
        directory,
        mode,
        links: u16_at(raw, 26),
        size,
        blocks,
    })
}

fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn entries(
    disk: &mut dyn DiskIo,
    dir: &Inode,
    this: u32,
    parent: u32,
) -> Result<BTreeMap<Vec<u8>, u32>, FsError> {
    require(dir.directory)?;
    let mut entries = BTreeMap::new();
    for (index, &block) in dir.blocks.iter().enumerate() {
        let raw = read_block(disk, block)?;
        let mut pos = 0;
        while pos < BLOCK {
            require(BLOCK - pos >= 8)?;
            let ino = u32_at(&raw, pos);
            let len = usize::from(u16_at(&raw, pos + 4));
            let name_len = usize::from(u16_at(&raw, pos + 6)); // FILETYPE is disabled.
            require(len >= 8 && len % 4 == 0 && len <= BLOCK - pos && name_len <= len - 8)?;
            let name = &raw[pos + 8..pos + 8 + name_len];
            if index == 0 && pos == 0 {
                require(ino == this && name == b"." && len == 12)?;
            } else if index == 0 && pos == 12 {
                require(ino == parent && name == b"..")?;
            } else if ino != 0 {
                require(name != b"." && name != b"..")?;
                require(valid_name(name) && entries.insert(name.to_vec(), ino).is_none())?;
            }
            pos += len;
        }
    }
    Ok(entries)
}

fn validate(
    disk: &mut dyn DiskIo,
    bytes: u64,
    name: &str,
    size: usize,
) -> Result<([u8; SECTOR], u32), FsError> {
    require(valid_name(name.as_bytes()) && (1..=SECTOR).contains(&size))?;
    // One 1 KiB block group, incl. block zero outside the group.
    require((6 * BLOCK as u64..=8193 * BLOCK as u64).contains(&bytes))?;
    let sb = read_block(disk, 1)?;
    require(u16_at(&sb, 56) == EXT_MAGIC && u16_at(&sb, STATE) == u16::from(VALID))?;
    let blocks = u32_at(&sb, 4);
    let inodes = u32_at(&sb, 0);
    let per_group = u32_at(&sb, 32);
    require(
        u64::from(blocks) * BLOCK as u64 == bytes
            && u32_at(&sb, 8) < blocks
            && u32_at(&sb, 20) == 1
            && zero(&sb[24..32])
            && (blocks - 1..=8192).contains(&per_group)
            && u32_at(&sb, 36) == per_group
            && (16..=8192).contains(&inodes)
            && inodes % 8 == 0
            && u32_at(&sb, 40) == inodes
            && u32_at(&sb, 72) == 0
            && u32_at(&sb, 76) == 1
            && u32_at(&sb, 84) == FIRST_INODE
            && u16_at(&sb, 88) as usize == INODE
            && zero(&sb[90..104])
            && u16_at(&sb, 206) == 0
            && zero(&sb[208..236])
            && u16_at(&sb, 254) == 0,
    )?;

    let desc = read_block(disk, 2)?;
    let block_map = u32_at(&desc, 0);
    let inode_map = u32_at(&desc, 4);
    let table = u32_at(&desc, 8);
    let table_blocks = inodes / 8;
    require(table >= 3 && table < blocks && table_blocks <= blocks - table)?;
    let mut owned = BTreeSet::from([1, 2]); // Primary superblock and descriptor.
    claim(&mut owned, blocks, block_map)?;
    claim(&mut owned, blocks, inode_map)?;
    for block in table..table + table_blocks {
        claim(&mut owned, blocks, block)?;
    }

    let bb = read_block(disk, block_map)?;
    let ib = read_block(disk, inode_map)?;
    require((blocks - 1..8192).all(|i| bit(&bb, i)) && (inodes..8192).all(|i| bit(&ib, i)))?;
    let mut live = BTreeMap::new();
    for block in 0..table_blocks {
        let raw = read_block(disk, table + block)?;
        for (index, slot) in raw.chunks_exact(INODE).enumerate() {
            let ino = block * 8 + index as u32 + 1;
            if ino < FIRST_INODE && ino != ROOT {
                // mke2fs may stamp the empty bad-block inode (1).
                require(
                    bit(&ib, ino - 1)
                        && (zero(slot) || (ino == 1 && zero(&slot[..8]) && zero(&slot[20..]))),
                )?;
            } else if bit(&ib, ino - 1) {
                live.insert(ino, parse_inode(slot, blocks, &mut owned)?);
            } else {
                require(zero(slot))?;
            }
        }
    }
    require((1..blocks).all(|block| bit(&bb, block - 1) == owned.contains(&block)))?;
    let free_blocks = blocks - 1 - owned.len() as u32;
    let free_inodes = inodes - (FIRST_INODE - 2) - live.len() as u32;
    require(
        u32_at(&sb, 12) == free_blocks
            && u16_at(&desc, 12) as u32 == free_blocks
            && u32_at(&sb, 16) == free_inodes
            && u16_at(&desc, 14) as u32 == free_inodes
            && u16_at(&desc, 16) == 2
            // mke2fs can set INODE_ZEROED even without checksum features.
            && u16_at(&desc, 18) & !4 == 0 && zero(&desc[20..32]),
    )?;

    // Verify the complete supported namespace: one root block, the empty
    // lost+found created by mke2fs, and singly linked regular root files.
    let root = live.remove(&ROOT).ok_or(FsError::NotSupported)?;
    require(root.links == 3 && root.blocks.len() == 1)?;
    let mut names = entries(disk, &root, ROOT, ROOT)?;
    let lost = names
        .remove(b"lost+found".as_slice())
        .ok_or(FsError::NotSupported)?;
    let child = live.remove(&lost).ok_or(FsError::NotSupported)?;
    require(child.links == 2)?;
    require(entries(disk, &child, lost, ROOT)?.is_empty())?;
    let mut target = None;
    for (entry, ino) in names {
        let file = live.remove(&ino).ok_or(FsError::NotSupported)?;
        require(!file.directory && file.links == 1)?;
        if entry == name.as_bytes() {
            if file.mode & 0o222 == 0 {
                return Err(FsError::PermissionDenied);
            }
            require(file.size == size)?;
            target = Some(file.blocks[0]);
        }
    }
    require(live.is_empty())?;
    Ok((
        sb[..SECTOR].try_into().unwrap(),
        target.ok_or(FsError::NotFound)?,
    ))
}
