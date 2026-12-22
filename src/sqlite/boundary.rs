//! Unforgeable readiness capability for a future owned SQLite worker.
//!
//! No supported OS boundary has been implemented here yet. Consequently this
//! module cannot currently issue a token, and the SQLite connection layer is
//! unreachable through safe code. A future implementation may construct a token
//! only after installing and verifying the documented per-worker capabilities.

use super::snapshot::{OwnedSnapshot, WorkerSnapshot};
use super::worker::WorkerRole;
use crate::error::{Error, ExitCode};
use std::marker::PhantomData;
use std::rc::Rc;

pub struct Ready<'a> {
    snapshot: &'a WorkerSnapshot,
    _role: &'a WorkerRole,
    _private: (),
    // A future thread-scoped boundary must not be transferable to another thread.
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl<'a> Ready<'a> {
    pub(super) fn snapshot(&self) -> &'a WorkerSnapshot {
        self.snapshot
    }
}

/// Fail closed until the platform worker boundary is implemented and verified.
pub fn install(_snapshot: &OwnedSnapshot) -> Result<Ready<'_>, &'static str> {
    Err("SQLite requires an owned worker launch")
}

pub(super) fn install_worker<'a>(
    role: &'a WorkerRole,
    snapshot: &'a WorkerSnapshot,
    cpu_seconds: u64,
) -> Result<Ready<'a>, Error> {
    role.recheck()?;
    snapshot
        .validate()
        .map_err(|message| Error::new(ExitCode::Unsupported, message))?;
    if !(1..=61).contains(&cpu_seconds) {
        return Err(Error::invalid("invalid SQLite worker CPU allowance"));
    }
    Err(Error::new(
        ExitCode::RuntimeUnavailable,
        "SQLite worker capability enforcement is unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::source::SourceIdentity;
    use std::fs;

    #[test]
    fn unavailable_boundary_never_issues_readiness() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("fixture.db");
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(&source, b"fixture bytes").unwrap();
        let captured = SourceIdentity::capture(&source).unwrap();
        let snapshot = OwnedSnapshot::create(&captured, &work, &[]).unwrap();
        assert!(install(&snapshot).is_err());
        snapshot.cleanup().unwrap();
    }
}
