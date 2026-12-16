//! Test-only recovery for one known create. A dirty flag is not a journal.

use super::{
    plan_create, require, write_sector, DiskIo, FsError, MountAccess, Sector, DIRTY, SECTOR,
};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    AlreadyClean,
    RolledBack,
    KeptPublished,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RecoveryError {
    /// No recovery writes were attempted.
    Rejected(FsError),
    /// Some writes may have reached the image. Reopen and revalidate with
    /// the same trusted inputs before attempting recovery again.
    Interrupted(FsError),
}

/// Recover only on an exclusively opened private regular image. `baseline`
/// must be the trusted, immutable, independently stored image immediately
/// before the one attempted `create(name, data)`. `capacity` is the actual
/// length of both open images in 512-byte sectors. The caller must enforce
/// those provenance and exclusivity requirements; DiskIo cannot prove them.
/// No other writer (including replace) or intervening operation is supported.
pub(crate) fn recover_create(
    disk: &mut dyn DiskIo,
    baseline: &mut dyn DiskIo,
    capacity: u64,
    access: MountAccess,
    name: &str,
    data: &[u8],
) -> Result<RecoveryOutcome, RecoveryError> {
    if access != MountAccess::ReadWrite || disk.is_read_only() {
        return Err(RecoveryError::Rejected(FsError::ReadOnly));
    }
    let (mut boot, rollback, outcome) =
        prepare(disk, baseline, capacity, name, data).map_err(RecoveryError::Rejected)?;
    if outcome == RecoveryOutcome::AlreadyClean {
        return Ok(outcome);
    }
    disk.flush().map_err(RecoveryError::Rejected)?;
    for (lba, bytes) in rollback {
        write_sector(disk, lba, &bytes).map_err(RecoveryError::Interrupted)?;
    }
    // Only this one byte changes; the clean state is reachable only after
    // every rollback barrier, or with an already durable published set.
    boot[106] = 0;
    write_sector(disk, 0, &boot).map_err(RecoveryError::Interrupted)?;
    Ok(outcome)
}

struct Observation {
    before: Sector,
    current: Sector,
}

type Rollback = Vec<(u64, Sector)>;

fn prepare(
    disk: &mut dyn DiskIo,
    baseline: &mut dyn DiskIo,
    capacity: u64,
    name: &str,
    data: &[u8],
) -> Result<(Sector, Rollback, RecoveryOutcome), FsError> {
    require(disk.sector_size() == SECTOR && baseline.sector_size() == SECTOR)?;
    require(baseline.is_read_only())?;
    let plan = plan_create(baseline, capacity, name, data)?;
    let [(publish_lba, published)] = plan.publish.as_slice() else {
        unreachable!("one publishing sector in create")
    };
    let mut observations = BTreeMap::new();
    for (lba, _) in &plan.hidden {
        observations.insert(
            *lba,
            Observation {
                before: [0; SECTOR],
                current: [0; SECTOR],
            },
        );
    }

    // Establish that there are no other changes, including in live data,
    // backup boot, unused FAT entries, and bytes beyond the cluster heap.
    // Read in bounded batches; only the sectors in the plan need retention.
    const BATCH: usize = 32;
    let (mut before, mut current) = ([0; BATCH * SECTOR], [0; BATCH * SECTOR]);
    let mut boot = [0; SECTOR];
    for start in (0..capacity).step_by(BATCH) {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled);
        }
        let len = (capacity - start).min(BATCH as u64) as usize * SECTOR;
        baseline.read(start, &mut before[..len])?;
        disk.read(start, &mut current[..len])?;
        for (i, (old, found)) in before[..len]
            .chunks_exact(SECTOR)
            .zip(current[..len].chunks_exact(SECTOR))
            .enumerate()
        {
            let lba = start + i as u64;
            if lba == 0 {
                require(old == plan.boot_sector)?;
                boot.copy_from_slice(found);
                check_boot(boot, plan.boot_sector)?;
            } else if let Some(observed) = observations.get_mut(&lba) {
                observed.before.copy_from_slice(old);
                observed.current.copy_from_slice(found);
            } else {
                require(old == found)?;
            }
        }
    }

    // The visible version differs from the fully staged version by one byte.
    // When visible, require all of the operation's final bytes, including
    // the full new data and both allocation structures.
    let staged = &plan
        .hidden
        .iter()
        .find(|(lba, _)| lba == publish_lba)
        .unwrap()
        .1;
    let marker = staged
        .iter()
        .zip(published)
        .position(|(a, b)| a != b)
        .unwrap();
    let visible = observations[publish_lba].current[marker] == published[marker];
    let dirty = boot[106] == DIRTY;
    let mut rollback = Vec::new();
    let mut frontier = false;
    for (i, (lba, after)) in plan.hidden.iter().enumerate() {
        let Observation { before, current } = &observations[lba];
        let metadata = i >= plan.payload_sectors;
        if boot[112] != 0xff {
            // No payload or metadata write can start until the initial boot
            // write (both dirty and unknown count) is durable.
            require(!visible && before == current)?;
        } else if visible {
            require(current == if lba == publish_lba { published } else { after })?;
        } else if !dirty && metadata {
            // A clean image cannot have hidden allocation or directory changes.
            require(before == current)?;
        } else if frontier {
            require(before == current)?;
        } else if current != after {
            // At most one sector can contain both old and new bytes. All
            // earlier sectors match the plan, all later sectors the baseline.
            require((0..SECTOR).all(|j| current[j] == before[j] || current[j] == after[j]))?;
            frontier = true;
        }
        if dirty && !visible && metadata && before != current {
            rollback.push((*lba, *before));
        }
    }

    if !dirty {
        return Ok((boot, rollback, RecoveryOutcome::AlreadyClean));
    }
    // Undo hidden directory sectors, bitmap and then FAT in reverse write
    // order. A crash during any undo remains a valid earlier create prefix
    // (possibly with a mixed frontier sector). Do not touch free data sectors.
    rollback.reverse();
    let outcome = if visible {
        RecoveryOutcome::KeptPublished
    } else {
        RecoveryOutcome::RolledBack
    };
    Ok((boot, rollback, outcome))
}

fn check_boot(mut current: Sector, before: Sector) -> Result<(), FsError> {
    require(matches!(current[106], 0 | DIRTY))?;
    require(current[112] == before[112] || current[112] == 0xff)?;
    current[106] = before[106];
    current[112] = before[112];
    require(current == before)
}
