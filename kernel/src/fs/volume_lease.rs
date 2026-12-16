//! Pure admission state for one storage registry. Serialize calls to the table;
//! never hold its lock across I/O. Every operation on a registered disk must
//! use the same table and registration, including probes and raw accesses.

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

const SECTOR_BYTES: usize = 512;

/// Identity supplied by the registry owner. It must follow the physical media
/// across reconnects and distinguish replacements. A slot, driver handle,
/// geometry, or on-media label is not sufficient evidence of identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaId(pub u128);

/// A physical registry slot and its current incarnation. Neither a partition
/// index nor a disk name/label identifies a registration.
#[derive(Clone, Debug)]
pub struct Registration {
    registry: Arc<()>,
    slot: u64,
    generation: u64,
}

/// All ranges and relative sectors use 512-byte units, including on 4Kn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    ReadOnly {
        start: u64,
        sectors: u64,
    },
    ReadWrite {
        start: u64,
        sectors: u64,
    },
    /// Reserves the whole registration, but addresses only the selected volume.
    Format {
        start: u64,
        sectors: u64,
    },
}

#[derive(Clone, Debug)]
pub struct Lease {
    registration: Registration,
    id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Read { sector: u64, bytes: usize },
    Write { sector: u64, bytes: usize },
    Flush,
}

/// An admission, not a driver handle. Keep it until the one admitted operation
/// has stopped accessing the device. Drop does not cancel or wait for I/O.
/// Dropping a write/flush ticket without finishing quarantines the media;
/// dropping a read ticket releases the admission on the next table call.
#[must_use = "finish the ticket explicitly before publishing an I/O result"]
#[derive(Debug)]
pub struct Ticket {
    registration: Registration,
    abandoned: Arc<AtomicBool>,
    disk_sector: Option<u64>,
}

impl Ticket {
    /// Absolute sector in 512-byte units, or `None` for a device flush.
    pub fn disk_sector(&self) -> Option<u64> {
        self.disk_sector
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Success, or an error known not to leave write state uncertain. The
    /// caller separately retains and returns the real I/O result.
    Known,
    /// The device explicitly rejected its cache barrier, or a write was
    /// blocked before submission because of that rejection. No data changed
    /// in this request, but no earlier write has been made durable by it.
    CacheBarrierRejected,
    /// A write may have changed media, or a flush left durability unknown.
    /// Also use this if an operation discovers an existing unknown write.
    /// A generic backend write/flush error alone is not proof of no change.
    UnknownWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidCapacity,
    AlreadyRegistered,
    StaleRegistration,
    StaleLease,
    StaleTicket,
    InvalidWindow,
    InvalidLength,
    OutOfBounds,
    ReadOnly,
    Conflict,
    Busy,
    Quarantined,
    IdExhausted,
    UnverifiedReconnect,
}

struct Grant {
    id: u64,
    start: u64,
    end: u64,
    writable: bool,
    exclusive: bool,
    dirty: bool,
}

impl Grant {
    fn sector(&self, sector: u64, bytes: usize) -> Result<u64, Error> {
        if bytes == 0 || bytes % SECTOR_BYTES != 0 {
            return Err(Error::InvalidLength);
        }
        let count = u64::try_from(bytes / SECTOR_BYTES).map_err(|_| Error::OutOfBounds)?;
        let end = sector.checked_add(count).ok_or(Error::OutOfBounds)?;
        if end > self.end - self.start {
            return Err(Error::OutOfBounds);
        }
        self.start.checked_add(sector).ok_or(Error::OutOfBounds)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Live,
    Revoked,
    RevokedUncertain,
    Quarantined,
    RetiredQuarantined,
}

struct Pending {
    lease: u64,
    abandoned: Arc<AtomicBool>,
    request: Request,
    fallback: Outcome,
}

struct Disk {
    registration: Registration,
    media: Option<MediaId>,
    sectors: u64,
    writable: bool,
    state: State,
    grants: Vec<Grant>,
    pending: Option<Pending>,
}

impl Disk {
    fn check_live(&self) -> Result<(), Error> {
        match self.state {
            State::Live => Ok(()),
            State::Revoked | State::RevokedUncertain | State::RetiredQuarantined => Err(Error::StaleRegistration),
            State::Quarantined => Err(Error::Quarantined),
        }
    }
}

pub struct LeaseTable {
    identity: Arc<()>,
    last_id: u64,
    disks: Vec<Disk>,
    unverified_reconnect_blocked: bool,
}

impl Default for LeaseTable {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseTable {
    pub fn new() -> Self {
        Self {
            identity: Arc::new(()),
            last_id: 0,
            disks: Vec::new(),
            unverified_reconnect_blocked: false,
        }
    }

    fn next_id(&mut self) -> Result<u64, Error> {
        self.last_id = self.last_id.checked_add(1).ok_or(Error::IdExhausted)?;
        Ok(self.last_id)
    }

    fn disk_index(&mut self, registration: &Registration) -> Result<usize, Error> {
        if !Arc::ptr_eq(&self.identity, &registration.registry) {
            return Err(Error::StaleRegistration);
        }
        self.reap_abandoned();
        self.disks
            .iter()
            .position(|disk| {
                disk.state != State::RetiredQuarantined
                    && disk.registration.slot == registration.slot
                    && disk.registration.generation == registration.generation
            })
            .ok_or(Error::StaleRegistration)
    }

    /// Register a device whose physical identity has been independently verified.
    #[allow(dead_code)] // Drivers currently do not provide that proof.
    pub fn register(
        &mut self, slot: u64, media: MediaId, sectors: u64, writable: bool,
    ) -> Result<Registration, Error> {
        self.register_inner(slot, Some(media), sectors, writable)
    }

    /// Admit an attachment, without asserting identity across attachments.
    /// The owner must ensure one registration per live device, and must
    /// revoke when the transport can no longer prove attachment continuity.
    pub fn register_unverified(
        &mut self, slot: u64, sectors: u64, writable: bool,
    ) -> Result<Registration, Error> {
        self.register_inner(slot, None, sectors, writable)
    }

    fn register_inner(
        &mut self, slot: u64, media: Option<MediaId>, sectors: u64, writable: bool,
    ) -> Result<Registration, Error> {
        if sectors == 0 {
            return Err(Error::InvalidCapacity);
        }
        self.reap_abandoned();
        if media.is_none() && self.unverified_reconnect_blocked {
            return Err(Error::UnverifiedReconnect);
        }
        let mut retired = None;
        for (index, disk) in self.disks.iter().enumerate() {
            if disk.state == State::RetiredQuarantined {
                if media.is_some() && disk.media == media {
                    retired = Some(index);
                }
                continue;
            }
            if disk.registration.slot != slot && (media.is_none() || disk.media != media) {
                continue;
            }
            return Err(if matches!(disk.state, State::Revoked | State::RevokedUncertain) {
                Error::Busy
            } else {
                Error::AlreadyRegistered
            });
        }
        let generation = self.next_id()?;
        let registration = Registration {
            registry: self.identity.clone(),
            slot,
            generation,
        };
        let disk = Disk {
            registration: registration.clone(),
            media,
            sectors,
            writable,
            state: if retired.is_some() {
                State::Quarantined
            } else {
                State::Live
            },
            grants: Vec::new(),
            pending: None,
        };
        if let Some(index) = retired {
            self.disks[index] = disk;
        } else {
            self.disks.push(disk);
        }
        Ok(registration)
    }

    pub fn acquire(&mut self, registration: &Registration, scope: Scope) -> Result<Lease, Error> {
        let index = self.disk_index(registration)?;
        let disk = &self.disks[index];
        disk.check_live()?;
        let (start, sectors, writable, exclusive) = match scope {
            Scope::ReadOnly { start, sectors } => (start, sectors, false, false),
            Scope::ReadWrite { start, sectors } => (start, sectors, true, false),
            Scope::Format { start, sectors } => (start, sectors, true, true),
        };
        if writable && !disk.writable {
            return Err(Error::ReadOnly);
        }
        let end = start.checked_add(sectors).ok_or(Error::InvalidWindow)?;
        if sectors == 0 || end > disk.sectors {
            return Err(Error::InvalidWindow);
        }
        if disk.grants.iter().any(|other| {
            exclusive
                || other.exclusive
                || (start < other.end && other.start < end && (writable || other.writable))
        }) {
            return Err(Error::Conflict);
        }
        let id = self.next_id()?;
        self.disks[index].grants.push(Grant {
            id,
            start,
            end,
            writable,
            exclusive,
            dirty: false,
        });
        Ok(Lease {
            registration: registration.clone(),
            id,
        })
    }

    /// Release after a clean unmount or failed setup. All copies of the lease
    /// become stale. A successful write recorded by finish_success must have
    /// been followed by a successful device flush, or release quarantines.
    pub fn release(&mut self, lease: &Lease) -> Result<(), Error> {
        let index = self.disk_index(&lease.registration)?;
        let disk = &mut self.disks[index];
        disk.check_live()?;
        if disk
            .pending
            .as_ref()
            .is_some_and(|pending| pending.lease == lease.id)
        {
            return Err(Error::Busy);
        }
        let grant = disk
            .grants
            .iter()
            .position(|grant| grant.id == lease.id)
            .ok_or(Error::StaleLease)?;
        if disk.grants[grant].dirty {
            return self.quarantine(index);
        }
        disk.grants.swap_remove(grant);
        Ok(())
    }

    /// Pin the registration and lease for one operation. A physical disk has
    /// at most one outstanding ticket, even for disjoint windows. This also
    /// serializes device-wide flush and logical-block read/modify/write.
    /// Requests are logical 512-byte ranges; the caller's backend must
    /// preserve bytes outside the request when writing larger blocks.
    pub fn begin(&mut self, lease: &Lease, request: Request) -> Result<Ticket, Error> {
        let index = self.disk_index(&lease.registration)?;
        let disk = &self.disks[index];
        disk.check_live()?;
        let grant = disk
            .grants
            .iter()
            .find(|grant| grant.id == lease.id)
            .ok_or(Error::StaleLease)?;
        let disk_sector = match request {
            Request::Read { sector, bytes } => Some(grant.sector(sector, bytes)?),
            Request::Write { sector, bytes } if grant.writable => {
                Some(grant.sector(sector, bytes)?)
            }
            Request::Flush if grant.writable => None,
            _ => return Err(Error::ReadOnly),
        };
        if disk.pending.is_some() {
            return Err(Error::Busy);
        }
        let abandoned = Arc::new(AtomicBool::new(false));
        self.disks[index].pending = Some(Pending {
            lease: lease.id,
            request,
            abandoned: abandoned.clone(),
            fallback: match request {
                Request::Read { .. } => Outcome::Known,
                Request::Write { .. } | Request::Flush => Outcome::UnknownWrite,
            },
        });
        Ok(Ticket {
            registration: lease.registration.clone(),
            abandoned,
            disk_sector,
        })
    }

    /// Complete after the backend has returned (or when no I/O was issued).
    /// Finish before publishing anything contingent on the operation; an
    /// error here means the result cannot be used for publication. Passing a
    /// ticket to a foreign table drops it as an abandoned ticket of its owner.
    pub fn finish(&mut self, ticket: Ticket, outcome: Outcome) -> Result<(), Error> {
        let index = self.disk_index(&ticket.registration)?;
        if !self.disks[index]
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.abandoned, &ticket.abandoned))
        {
            return Err(Error::StaleTicket);
        }
        self.complete(index, outcome)
    }

    fn reap_abandoned(&mut self) {
        // Reverse order: swap_remove only moves an entry already visited.
        for index in (0..self.disks.len()).rev() {
            if let Some(pending) = &self.disks[index].pending {
                if pending.abandoned.load(Ordering::Acquire) {
                    let outcome = pending.fallback;
                    let _ = self.complete(index, outcome);
                }
            }
        }
    }

    /// Record a known success separately from definite rejection. Only a
    /// successful flush certifies that prior data commands are durable.
    pub fn finish_success(&mut self, ticket: Ticket) -> Result<(), Error> {
        let index = self.disk_index(&ticket.registration)?;
        let disk = &mut self.disks[index];
        let pending = disk.pending.as_ref()
            .filter(|pending| Arc::ptr_eq(&pending.abandoned, &ticket.abandoned))
            .ok_or(Error::StaleTicket)?;
        match pending.request {
            Request::Write { .. } => {
                if let Some(grant) = disk.grants.iter_mut().find(|g| g.id == pending.lease) {
                    grant.dirty = true;
                }
            }
            Request::Flush => disk.grants.iter_mut().for_each(|grant| grant.dirty = false),
            Request::Read { .. } => (),
        }
        self.complete(index, Outcome::Known)
    }

    fn quarantine(&mut self, index: usize) -> Result<(), Error> {
        let disk = &mut self.disks[index];
        if disk.media.is_none() {
            // The next connection could be this medium in *any* slot.
            self.unverified_reconnect_blocked = true;
        }
        disk.state = if matches!(disk.state, State::Revoked | State::RevokedUncertain) {
            State::RetiredQuarantined
        } else {
            State::Quarantined
        };
        disk.grants.clear();
        Err(Error::Quarantined)
    }

    pub fn check_registration(&mut self, registration: &Registration) -> Result<(), Error> {
        let index = self.disk_index(registration)?;
        self.disks[index].check_live()
    }

    fn complete(&mut self, index: usize, outcome: Outcome) -> Result<(), Error> {
        let disk = &mut self.disks[index];
        disk.pending = None;
        // The barrier covers the whole disk, including dirty grants other
        // than the one that requested it. A rejection cannot clear them.
        let rejected_with_dirty_writes = outcome == Outcome::CacheBarrierRejected
            && disk.grants.iter().any(|grant| grant.dirty);
        if outcome == Outcome::UnknownWrite || rejected_with_dirty_writes
            || disk.state == State::RevokedUncertain
        {
            return self.quarantine(index);
        }
        if disk.state == State::Revoked {
            self.disks.swap_remove(index);
            return Err(Error::StaleRegistration);
        }
        Ok(())
    }

    /// Invalidate all handles immediately. If an operation was admitted, the
    /// slot stays reserved until its completion; revoke does not cancel I/O.
    /// Retiring a quarantined registration preserves the media quarantine.
    pub fn revoke(&mut self, registration: &Registration) -> Result<(), Error> {
        let index = self.disk_index(registration)?;
        let disk = &mut self.disks[index];
        if matches!(disk.state, State::Revoked | State::RevokedUncertain) {
            return Err(Error::StaleRegistration);
        }
        let dirty = disk.grants.iter().any(|grant| grant.dirty);
        let unverified_mutation = disk.media.is_none() && disk.pending.as_ref()
            .is_some_and(|pending| pending.fallback == Outcome::UnknownWrite);
        if (dirty || unverified_mutation) && disk.media.is_none() {
            self.unverified_reconnect_blocked = true;
        }
        if disk.pending.is_some() {
            disk.state = if dirty || unverified_mutation { State::RevokedUncertain } else { State::Revoked };
            disk.grants.clear();
        } else if dirty || disk.state == State::Quarantined {
            disk.state = State::RetiredQuarantined;
        } else {
            self.disks.swap_remove(index);
        }
        Ok(())
    }
}
