//! Lifecycle of one staged create or replacement. This model owns no file,
//! invokes no I/O itself, and does nothing on drop.
//!
//! The first consumer is the host-only exFAT one-sector replacement. Its
//! staging is in RAM; durability and volume admission belong to the backend.
//! For a future VFS adapter: apply `open` after `fs::resolve_fs` and before
//! `FileSystem::stage`. Keep the session alongside `PendingWrite` and drive it
//! from `operations::publish` and the staged branch of `operations::transfer_file`.
//! A backend must stage out of sight and revalidate the destination at publish
//! time. `File::close`, `FileSystem::sync` and `DiskIo::flush` are not publication
//! hooks. An error from any existing backend needs classification before it can
//! be mapped to `PublishFailure`; do not assume it left the destination unchanged.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MountAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteSupport {
    Unsupported,
    Staged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OpenError {
    ReadOnly,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    Staging,
    Flushed,
    AbortRequired,
    Committed,
    Aborted,
    CleanupFailed,
    PublishUnknown,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum StepError<E> {
    InvalidState(State),
    Backend(E),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PublishFailure<E> {
    /// Destination is unchanged and the private staging area can still be aborted.
    /// This does not promise unchanged volume bookkeeping (e.g. a dirty bit).
    Unpublished(E),
    /// Publication succeeded, but a subsequent step failed (e.g. reclamation
    /// or recording that the volume is clean).
    /// Report the error without aborting or treating the destination as unchanged.
    Published(E),
    /// Backend cannot rule out publication (including after a lost write or
    /// barrier acknowledgement). Do not retry or abort: recovery
    /// must inspect the actual destination before modifying it.
    Unknown(E),
}

#[derive(Debug)]
#[must_use = "a staged write must be explicitly committed or aborted"]
pub(crate) struct WriteSession {
    state: State,
}

impl WriteSession {
    /// Admission only; does not open a file, allocate staging, or truncate.
    pub(crate) fn open(access: MountAccess, support: WriteSupport) -> Result<Self, OpenError> {
        match (access, support) {
            (MountAccess::ReadOnly, _) => Err(OpenError::ReadOnly),
            (_, WriteSupport::Unsupported) => Err(OpenError::Unsupported),
            (MountAccess::ReadWrite, WriteSupport::Staged) => Ok(Self {
                state: State::Staging,
            }),
        }
    }

    /// Apply one mutation (e.g. write or truncate) to private staging only.
    /// The caller must handle short writes before proceeding to `flush`.
    pub(crate) fn mutate<T, E>(
        &mut self,
        update: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, StepError<E>> {
        match self.state {
            State::Staging | State::Flushed => {
                self.step(update, State::Staging, State::AbortRequired)
            }
            state => Err(StepError::InvalidState(state)),
        }
    }

    /// Prepare private data and metadata for publication; no change to the
    /// destination name. Even empty staging must be flushed once. A failed
    /// flush may have had partial effects, so the session may only abort.
    pub(crate) fn flush<E>(
        &mut self,
        flush: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), StepError<E>> {
        match self.state {
            State::Staging => self.step(flush, State::Flushed, State::AbortRequired),
            State::Flushed => Ok(()),
            state => Err(StepError::InvalidState(state)),
        }
    }

    /// Publish fully flushed staging. `Ok` and `Published` both imply that the
    /// destination is visible. Persistence (fsync) is a separate guarantee.
    pub(crate) fn commit<E>(
        &mut self,
        publish: impl FnOnce() -> Result<(), PublishFailure<E>>,
    ) -> Result<(), StepError<PublishFailure<E>>> {
        if self.state != State::Flushed {
            return Err(StepError::InvalidState(self.state));
        }
        match publish() {
            Ok(()) => {
                self.state = State::Committed;
                Ok(())
            }
            Err(error) => {
                self.state = match &error {
                    PublishFailure::Unpublished(_) => State::AbortRequired,
                    PublishFailure::Published(_) => State::Committed,
                    PublishFailure::Unknown(_) => State::PublishUnknown,
                };
                Err(StepError::Backend(error))
            }
        }
    }

    /// Discard private staging, never the visible destination. On failure,
    /// report cleanup separately from the original error. Recovery of private
    /// resources is backend-specific; this session will not retry cleanup.
    pub(crate) fn abort<E>(
        &mut self,
        discard: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), StepError<E>> {
        match self.state {
            State::Staging | State::Flushed | State::AbortRequired => {
                self.step(discard, State::Aborted, State::CleanupFailed)
            }
            state => Err(StepError::InvalidState(state)),
        }
    }

    fn step<T, E>(
        &mut self,
        action: impl FnOnce() -> Result<T, E>,
        success: State,
        failure: State,
    ) -> Result<T, StepError<E>> {
        match action() {
            Ok(value) => {
                self.state = success;
                Ok(value)
            }
            Err(error) => {
                self.state = failure;
                Err(StepError::Backend(error))
            }
        }
    }
}
