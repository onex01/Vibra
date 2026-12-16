#[path = "../../../kernel/src/fs/write_contract.rs"]
mod write_contract;

use write_contract::{
    MountAccess, OpenError, PublishFailure, State, StepError, WriteSession, WriteSupport,
};

fn open() -> WriteSession {
    WriteSession::open(MountAccess::ReadWrite, WriteSupport::Staged).unwrap()
}

fn assert_terminal(session: &mut WriteSession, state: State) {
    fn unexpected<E>() -> Result<(), E> {
        panic!("terminal session invoked a backend callback")
    }
    assert_eq!(
        session.mutate(unexpected::<()>),
        Err(StepError::InvalidState(state))
    );
    assert_eq!(
        session.flush(unexpected::<()>),
        Err(StepError::InvalidState(state))
    );
    assert_eq!(
        session.commit(unexpected::<PublishFailure<()>>),
        Err(StepError::InvalidState(state))
    );
    assert_eq!(
        session.abort(unexpected::<()>),
        Err(StepError::InvalidState(state))
    );
}

#[test]
fn write_open_requires_both_explicit_rw_mount_and_backend_support() {
    for support in [WriteSupport::Staged, WriteSupport::Unsupported] {
        assert_eq!(
            WriteSession::open(MountAccess::ReadOnly, support).unwrap_err(),
            OpenError::ReadOnly
        );
    }
    assert_eq!(
        WriteSession::open(MountAccess::ReadWrite, WriteSupport::Unsupported).unwrap_err(),
        OpenError::Unsupported
    );
    assert!(WriteSession::open(MountAccess::ReadWrite, WriteSupport::Staged).is_ok());
}

#[test]
fn mutation_after_flush_requires_fresh_flush_before_publication() {
    let mut session = open();
    let mut visible = Some("old");
    let mut staged = "first draft";
    let mut prepared = None;

    assert_eq!(
        session.commit::<()>(|| panic!("must flush even empty staging")),
        Err(StepError::InvalidState(State::Staging))
    );
    session
        .flush(|| {
            prepared = Some(staged);
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(visible, Some("old"));
    assert_eq!(prepared, Some("first draft"));
    session
        .flush::<()>(|| panic!("repeated flush should be a no-op"))
        .unwrap();

    session
        .mutate(|| {
            staged = "final draft";
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(
        session.commit::<()>(|| panic!("cannot publish stale flush")),
        Err(StepError::InvalidState(State::Staging))
    );
    session
        .flush(|| {
            prepared = Some(staged);
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(visible, Some("old"));
    session
        .commit(|| {
            visible = prepared.take();
            Ok::<_, PublishFailure<()>>(())
        })
        .unwrap();
    assert_eq!(visible, Some("final draft"));
    assert_terminal(&mut session, State::Committed);
}

#[test]
fn failed_mutation_or_flush_blocks_publication_and_allows_abort() {
    for fail_flush in [false, true] {
        let mut session = open();
        let mut staged = Vec::new();
        let write_result = session.mutate(|| {
            staged.extend_from_slice(b"partial");
            if fail_flush {
                Ok(())
            } else {
                Err("write failed")
            }
        });
        if fail_flush {
            write_result.unwrap();
            assert_eq!(
                session.flush(|| Err("flush failed")),
                Err(StepError::Backend("flush failed"))
            );
        } else {
            assert_eq!(write_result, Err(StepError::Backend("write failed")));
        }
        assert_eq!(
            session.mutate::<(), ()>(|| panic!("cannot mutate failed staging")),
            Err(StepError::InvalidState(State::AbortRequired))
        );
        assert_eq!(
            session.flush::<()>(|| panic!("cannot retry failed staging")),
            Err(StepError::InvalidState(State::AbortRequired))
        );
        assert_eq!(
            session.commit::<()>(|| panic!("cannot publish failed staging")),
            Err(StepError::InvalidState(State::AbortRequired))
        );
        session
            .abort(|| {
                staged.clear();
                Ok::<_, ()>(())
            })
            .unwrap();
        assert!(staged.is_empty());
        assert_terminal(&mut session, State::Aborted);
    }
}

#[test]
fn abort_can_discard_either_unflushed_or_flushed_staging_without_publishing() {
    for flushed in [false, true] {
        let mut session = open();
        let (visible, mut staged) = (Some("old"), Some("draft"));
        if flushed {
            session.flush(|| Ok::<_, ()>(())).unwrap();
        }
        session
            .abort(|| {
                staged = None;
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!((visible, staged), (Some("old"), None));
        assert_terminal(&mut session, State::Aborted);
    }
}

#[test]
fn definite_publish_failure_keeps_primary_error_separate_from_cleanup_failure() {
    let mut session = open();
    session.flush(|| Ok::<_, ()>(())).unwrap();
    let original = session.commit(|| Err(PublishFailure::Unpublished("destination conflict")));
    assert_eq!(
        session.commit::<()>(|| panic!("cannot retry publication")),
        Err(StepError::InvalidState(State::AbortRequired))
    );
    let cleanup = session.abort(|| Err("cleanup I/O failure"));
    assert_eq!(
        original,
        Err(StepError::Backend(PublishFailure::Unpublished(
            "destination conflict"
        )))
    );
    assert_eq!(cleanup, Err(StepError::Backend("cleanup I/O failure")));
    assert_terminal(&mut session, State::CleanupFailed);
}

#[test]
fn ambiguous_failure_after_publish_must_not_remove_the_new_destination() {
    let mut session = open();
    let (mut visible, mut staged) = (Some("old"), Some("draft"));
    session.flush(|| Ok::<_, ()>(())).unwrap();
    let error = session.commit(|| {
        let new = staged.take();
        assert_eq!(visible, Some("old"));
        visible = new;
        Err(PublishFailure::Unknown("lost acknowledgement"))
    });
    assert_eq!(
        error,
        Err(StepError::Backend(PublishFailure::Unknown(
            "lost acknowledgement"
        )))
    );
    assert_terminal(&mut session, State::PublishUnknown);
    assert_eq!(visible, Some("draft"));
}

#[test]
fn post_publish_failure_reports_error_without_rolling_back_destination() {
    let mut session = open();
    // Publishing a new empty file still changes the namespace.
    let mut visible = None;
    assert_eq!(
        session.commit::<()>(|| panic!("empty staging still needs a flush")),
        Err(StepError::InvalidState(State::Staging))
    );
    session.flush(|| Ok::<_, ()>(())).unwrap();
    assert_eq!(visible, None);
    let error = session.commit(|| {
        visible = Some("");
        Err(PublishFailure::Published("reclaiming old resources failed"))
    });
    assert_eq!(
        error,
        Err(StepError::Backend(PublishFailure::Published(
            "reclaiming old resources failed"
        )))
    );
    assert_terminal(&mut session, State::Committed);
    assert_eq!(visible, Some(""));
}
