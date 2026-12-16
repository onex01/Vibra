#[path = "../../../kernel/src/fs/volume_lease.rs"]
mod volume_lease;

use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use volume_lease::{Error, LeaseTable, MediaId, Outcome, Request, Scope};

fn ro(start: u64, sectors: u64) -> Scope {
    Scope::ReadOnly { start, sectors }
}

fn rw(start: u64, sectors: u64) -> Scope {
    Scope::ReadWrite { start, sectors }
}

fn format(start: u64, sectors: u64) -> Scope {
    Scope::Format { start, sectors }
}

fn read(sector: u64, bytes: usize) -> Request {
    Request::Read { sector, bytes }
}

fn write(sector: u64, bytes: usize) -> Request {
    Request::Write { sector, bytes }
}

#[test]
fn overlapping_readers_coexist_and_each_blocks_an_overlapping_writer() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let a = table.acquire(&disk, ro(8, 32)).unwrap();
    let b = table.acquire(&disk, ro(16, 32)).unwrap();
    assert_eq!(
        table.acquire(&disk, rw(24, 1)).unwrap_err(),
        Error::Conflict
    );
    table.release(&a).unwrap();
    assert_eq!(
        table.acquire(&disk, rw(24, 1)).unwrap_err(),
        Error::Conflict
    );
    table.release(&b).unwrap();
    assert!(table.acquire(&disk, rw(24, 1)).is_ok());
}

#[test]
fn write_window_blocks_aliases_and_containment_but_not_adjacent_windows() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    table.acquire(&disk, rw(16, 16)).unwrap();
    for (start, sectors) in [(16, 16), (16, 1), (17, 15), (0, 128), (15, 2), (31, 2)] {
        assert_eq!(
            table.acquire(&disk, ro(start, sectors)).unwrap_err(),
            Error::Conflict
        );
        assert_eq!(
            table.acquire(&disk, rw(start, sectors)).unwrap_err(),
            Error::Conflict
        );
    }
    table.acquire(&disk, rw(0, 16)).unwrap();
    table.acquire(&disk, rw(32, 96)).unwrap();
}

#[test]
fn format_conflicts_with_every_live_window_of_its_disk() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let other = table.register(4, MediaId(40), 128, true).unwrap();
    for scope in [ro(127, 1), rw(127, 1)] {
        let lease = table.acquire(&disk, scope).unwrap();
        assert_eq!(
            table.acquire(&disk, format(16, 8)).unwrap_err(),
            Error::Conflict
        );
        table.release(&lease).unwrap();
    }
    let format_lease = table.acquire(&disk, format(16, 8)).unwrap();
    for scope in [ro(0, 1), rw(127, 1), format(64, 8)] {
        assert_eq!(table.acquire(&disk, scope).unwrap_err(), Error::Conflict);
    }
    table.acquire(&other, format(16, 8)).unwrap();
    for (request, absolute) in [(read(0, 512), 16), (write(7, 512), 23)] {
        let ticket = table.begin(&format_lease, request).unwrap();
        assert_eq!(ticket.disk_sector(), Some(absolute));
        table.finish(ticket, Outcome::Known).unwrap();
    }
    for request in [read(8, 512), write(8, 512), write(7, 1024)] {
        assert_eq!(
            table.begin(&format_lease, request).unwrap_err(),
            Error::OutOfBounds
        );
    }
    let flush = table.begin(&format_lease, Request::Flush).unwrap();
    assert_eq!(flush.disk_sector(), None);
    table.finish(flush, Outcome::Known).unwrap();
    table.release(&format_lease).unwrap();
    table.acquire(&disk, rw(127, 1)).unwrap();
}

#[test]
fn invalid_registration_and_windows_do_not_create_grants() {
    let mut table = LeaseTable::new();
    assert_eq!(
        table.register(3, MediaId(30), 0, true).unwrap_err(),
        Error::InvalidCapacity
    );
    let disk = table.register(3, MediaId(30), u64::MAX, true).unwrap();
    assert_eq!(
        table.register(3, MediaId(30), 128, false).unwrap_err(),
        Error::AlreadyRegistered
    );
    for scope in [
        ro(0, 0),
        rw(0, 0),
        ro(u64::MAX, 1),
        rw(u64::MAX - 3, 4),
        format(0, 0),
        format(u64::MAX - 3, 4),
    ] {
        assert_eq!(
            table.acquire(&disk, scope).unwrap_err(),
            Error::InvalidWindow
        );
    }
    let last = table.acquire(&disk, rw(u64::MAX - 1, 1)).unwrap();
    let ticket = table.begin(&last, write(0, 512)).unwrap();
    assert_eq!(ticket.disk_sector(), Some(u64::MAX - 1));
    table.finish(ticket, Outcome::Known).unwrap();
    let small = table.register(4, MediaId(40), 10, true).unwrap();
    for scope in [ro(9, 2), rw(10, 1), rw(11, 1), format(9, 2)] {
        assert_eq!(
            table.acquire(&small, scope).unwrap_err(),
            Error::InvalidWindow
        );
    }
    table.acquire(&small, format(9, 1)).unwrap();
}

#[test]
fn requests_use_relative_512_byte_sectors_and_check_the_entire_buffer() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let lease = table.acquire(&disk, rw(17, 16)).unwrap();
    for request in [read(0, 0), read(0, 1), write(0, 511), write(0, 513)] {
        assert_eq!(
            table.begin(&lease, request).unwrap_err(),
            Error::InvalidLength
        );
    }
    for request in [
        read(16, 512),
        write(9, 4096),
        read(u64::MAX, 512),
        read(u64::MAX - 1, 1024),
    ] {
        assert_eq!(
            table.begin(&lease, request).unwrap_err(),
            Error::OutOfBounds
        );
    }
    for (request, absolute) in [
        (read(0, 4096), 17),
        (write(8, 4096), 25),
        (read(15, 512), 32),
    ] {
        let ticket = table.begin(&lease, request).unwrap();
        assert_eq!(ticket.disk_sector(), Some(absolute));
        table.finish(ticket, Outcome::Known).unwrap();
    }
    let flush = table.begin(&lease, Request::Flush).unwrap();
    assert_eq!(flush.disk_sector(), None);
    table.finish(flush, Outcome::Known).unwrap();
}

#[test]
fn read_only_media_and_read_only_leases_refuse_mutation() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, false).unwrap();
    for scope in [rw(0, 1), format(16, 8)] {
        assert_eq!(table.acquire(&disk, scope).unwrap_err(), Error::ReadOnly);
    }
    let writable_disk = table.register(4, MediaId(40), 128, true).unwrap();
    for registration in [&disk, &writable_disk] {
        let lease = table.acquire(registration, ro(0, 1)).unwrap();
        for request in [write(0, 512), Request::Flush] {
            assert_eq!(table.begin(&lease, request).unwrap_err(), Error::ReadOnly);
        }
        let read = table.begin(&lease, read(0, 512)).unwrap();
        table.finish(read, Outcome::Known).unwrap();
    }
}

#[test]
fn stale_lease_cannot_touch_a_new_operation() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let old = table.acquire(&disk, rw(0, 16)).unwrap();
    let copy = old.clone();
    let old_ticket = table.begin(&old, write(0, 512)).unwrap();
    table.finish(old_ticket, Outcome::Known).unwrap();
    table.release(&old).unwrap();

    let new = table.acquire(&disk, rw(0, 16)).unwrap();
    let pending = table.begin(&new, write(0, 512)).unwrap();
    assert_eq!(
        table.begin(&copy, read(0, 512)).unwrap_err(),
        Error::StaleLease
    );
    assert_eq!(table.release(&copy), Err(Error::StaleLease));
    assert_eq!(table.release(&new), Err(Error::Busy));
    table.finish(pending, Outcome::Known).unwrap();
    table.release(&new).unwrap();
}

#[test]
fn tickets_serialize_a_physical_disk_without_blocking_other_disks() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let other = table.register(4, MediaId(40), 128, true).unwrap();
    let a = table.acquire(&disk, rw(0, 1)).unwrap();
    let b = table.acquire(&disk, rw(1, 1)).unwrap();
    let independent = table.acquire(&other, rw(0, 1)).unwrap();
    let pending = table.begin(&a, write(0, 512)).unwrap();
    assert_eq!(table.begin(&b, read(0, 512)).unwrap_err(), Error::Busy);
    assert_eq!(table.begin(&b, Request::Flush).unwrap_err(), Error::Busy);
    assert_eq!(table.release(&a), Err(Error::Busy));
    table.release(&b).unwrap();
    let other_pending = table.begin(&independent, write(0, 512)).unwrap();
    table.finish(other_pending, Outcome::Known).unwrap();
    table.finish(pending, Outcome::Known).unwrap();
    table.release(&a).unwrap();
}

#[test]
fn revocation_blocks_new_requests_and_drains_before_slot_reuse() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let lease = table.acquire(&disk, rw(0, 128)).unwrap();
    let pending = table.begin(&lease, write(0, 512)).unwrap();
    table.revoke(&disk).unwrap();
    assert_eq!(
        table.acquire(&disk, ro(0, 1)).unwrap_err(),
        Error::StaleRegistration
    );
    assert_eq!(
        table.begin(&lease, read(0, 512)).unwrap_err(),
        Error::StaleRegistration
    );
    assert_eq!(table.release(&lease), Err(Error::StaleRegistration));
    assert_eq!(table.revoke(&disk), Err(Error::StaleRegistration));
    assert_eq!(
        table.register(3, MediaId(30), 16, true).unwrap_err(),
        Error::Busy
    );
    assert_eq!(
        table.register(8, MediaId(30), 16, true).unwrap_err(),
        Error::Busy
    );
    assert_eq!(
        table.register(3, MediaId(31), 16, true).unwrap_err(),
        Error::Busy
    );
    assert_eq!(
        table.finish(pending, Outcome::Known),
        Err(Error::StaleRegistration)
    );

    let replacement = table.register(3, MediaId(30), 16, true).unwrap();
    let fresh = table.acquire(&replacement, format(8, 8)).unwrap();
    assert_eq!(table.revoke(&disk), Err(Error::StaleRegistration));
    assert_eq!(
        table.register(8, MediaId(30), 16, true).unwrap_err(),
        Error::AlreadyRegistered
    );
    let ticket = table.begin(&fresh, write(7, 512)).unwrap();
    assert_eq!(ticket.disk_sector(), Some(15));
    table.finish(ticket, Outcome::Known).unwrap();
}

#[test]
fn unknown_write_after_revoke_follows_the_media_across_reconnects() {
    let mut table = LeaseTable::new();
    let media = MediaId(30);
    let disk = table.register(3, media, 128, true).unwrap();
    let lease = table.acquire(&disk, rw(0, 16)).unwrap();
    let pending = table.begin(&lease, write(0, 512)).unwrap();
    table.revoke(&disk).unwrap();
    assert_eq!(
        table.finish(pending, Outcome::UnknownWrite),
        Err(Error::Quarantined)
    );
    assert_eq!(table.revoke(&disk), Err(Error::StaleRegistration));

    // A verified different medium with identical geometry can reuse the slot.
    let replacement = table.register(3, MediaId(31), 128, true).unwrap();
    let fresh = table.acquire(&replacement, format(16, 8)).unwrap();
    let ticket = table.begin(&fresh, write(0, 512)).unwrap();
    table.finish(ticket, Outcome::Known).unwrap();

    // Neither a new slot nor a geometry change clears the old uncertainty.
    let reconnected = table.register(4, media, 256, true).unwrap();
    assert_eq!(
        table.acquire(&reconnected, ro(0, 1)).unwrap_err(),
        Error::Quarantined
    );
    table.revoke(&reconnected).unwrap();
    let reconnected_again = table.register(5, media, 128, true).unwrap();
    assert_eq!(
        table
            .acquire(&reconnected_again, format(16, 8))
            .unwrap_err(),
        Error::Quarantined
    );
}

#[test]
fn ambiguous_write_or_flush_quarantines_the_entire_registration() {
    for failing in [write(0, 512), Request::Flush] {
        let mut table = LeaseTable::new();
        let disk = table.register(3, MediaId(30), 128, true).unwrap();
        let other = table.register(4, MediaId(40), 128, true).unwrap();
        let independent = table.acquire(&other, rw(0, 16)).unwrap();
        let writer = table.acquire(&disk, rw(0, 16)).unwrap();
        let reader = table.acquire(&disk, ro(16, 16)).unwrap();

        // A definitely rejected request can finish without retiring the media.
        let first = table.begin(&writer, failing).unwrap();
        table.finish(first, Outcome::Known).unwrap();
        let failed = table.begin(&writer, failing).unwrap();
        assert_eq!(
            table.finish(failed, Outcome::UnknownWrite),
            Err(Error::Quarantined)
        );

        for scope in [ro(64, 16), rw(64, 16), format(16, 8)] {
            assert_eq!(table.acquire(&disk, scope).unwrap_err(), Error::Quarantined);
        }
        assert_eq!(
            table.begin(&reader, read(0, 512)).unwrap_err(),
            Error::Quarantined
        );
        assert_eq!(
            table.begin(&writer, failing).unwrap_err(),
            Error::Quarantined
        );
        assert_eq!(table.release(&writer), Err(Error::Quarantined));
        assert_eq!(
            table.register(3, MediaId(30), 128, true).unwrap_err(),
            Error::AlreadyRegistered
        );
        let ticket = table.begin(&independent, write(0, 512)).unwrap();
        table.finish(ticket, Outcome::Known).unwrap();

        table.revoke(&disk).unwrap();
        let replacement = table.register(3, MediaId(30), 128, true).unwrap();
        assert_eq!(
            table.begin(&reader, read(0, 512)).unwrap_err(),
            Error::StaleRegistration
        );
        assert_eq!(
            table.acquire(&replacement, format(16, 8)).unwrap_err(),
            Error::Quarantined
        );
    }
}

#[test]
fn dropping_a_read_unblocks_the_disk_and_drains_a_revoked_slot() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let lease = table.acquire(&disk, ro(0, 16)).unwrap();
    let pending = table.begin(&lease, read(0, 512)).unwrap();
    assert_eq!(table.release(&lease), Err(Error::Busy));
    drop(pending);
    table.release(&lease).unwrap();

    let lease = table.acquire(&disk, ro(0, 16)).unwrap();
    let pending = table.begin(&lease, read(0, 512)).unwrap();
    table.revoke(&disk).unwrap();
    drop(pending);
    let reconnected = table.register(3, MediaId(30), 128, true).unwrap();
    table.acquire(&reconnected, rw(0, 16)).unwrap();
}

#[test]
fn dropping_write_or_flush_quarantines_before_and_after_revoke() {
    for request in [write(0, 512), Request::Flush] {
        for revoke_first in [false, true] {
            let mut table = LeaseTable::new();
            let disk = table.register(3, MediaId(30), 128, true).unwrap();
            let lease = table.acquire(&disk, rw(0, 16)).unwrap();
            let pending = table.begin(&lease, request).unwrap();
            if revoke_first {
                table.revoke(&disk).unwrap();
            }
            drop(pending);
            if !revoke_first {
                assert_eq!(
                    table.begin(&lease, request).unwrap_err(),
                    Error::Quarantined
                );
                table.revoke(&disk).unwrap();
            }
            let reconnected = table.register(4, MediaId(30), 128, true).unwrap();
            assert_eq!(
                table.acquire(&reconnected, ro(16, 1)).unwrap_err(),
                Error::Quarantined
            );
        }
    }
}

#[test]
fn unwinding_with_a_live_write_ticket_quarantines_the_media() {
    let mut table = LeaseTable::new();
    let disk = table.register(3, MediaId(30), 128, true).unwrap();
    let lease = table.acquire(&disk, rw(0, 16)).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ticket = table.begin(&lease, write(0, 512)).unwrap();
        panic!("unwind before finishing the write");
    }));
    assert!(result.is_err());
    assert_eq!(
        table.acquire(&disk, ro(16, 1)).unwrap_err(),
        Error::Quarantined
    );
}

#[test]
fn handles_from_another_registry_are_rejected_even_when_slots_match() {
    let mut a = LeaseTable::new();
    let mut b = LeaseTable::new();
    let a_disk = a.register(3, MediaId(30), 128, true).unwrap();
    let b_disk = b.register(3, MediaId(30), 128, true).unwrap();
    let a_lease = a.acquire(&a_disk, rw(0, 16)).unwrap();
    let b_lease = b.acquire(&b_disk, rw(0, 16)).unwrap();
    let a_ticket = a.begin(&a_lease, write(0, 512)).unwrap();
    let b_ticket = b.begin(&b_lease, write(0, 512)).unwrap();
    assert_eq!(
        b.acquire(&a_disk, ro(32, 16)).unwrap_err(),
        Error::StaleRegistration
    );
    assert_eq!(b.release(&a_lease), Err(Error::StaleRegistration));
    assert_eq!(
        b.finish(a_ticket, Outcome::UnknownWrite),
        Err(Error::StaleRegistration)
    );
    b.finish(b_ticket, Outcome::Known).unwrap();
    assert_eq!(
        a.begin(&a_lease, write(0, 512)).unwrap_err(),
        Error::Quarantined
    );
}

#[test]
fn racing_writers_have_one_winner_until_the_grant_is_released() {
    let table = Arc::new(Mutex::new(LeaseTable::new()));
    let disk = table
        .lock()
        .unwrap()
        .register(3, MediaId(30), 128, true)
        .unwrap();
    let start = Arc::new(Barrier::new(3));
    let contenders = [8, 12].map(|offset| {
        let (table, disk, start) = (table.clone(), disk.clone(), start.clone());
        thread::spawn(move || {
            start.wait();
            table.lock().unwrap().acquire(&disk, rw(offset, 16))
        })
    });
    start.wait();
    let [a, b] = contenders.map(|join| join.join().unwrap());
    let winner = match (a, b) {
        (Ok(lease), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(lease)) => lease,
        results => panic!("expected one writer and one conflict, got {results:?}"),
    };
    let mut table = table.lock().unwrap();
    table.release(&winner).unwrap();
    table.acquire(&disk, rw(12, 16)).unwrap();
}
