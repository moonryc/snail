//! Worker-only OS readiness, borrowing the launch role and verified copy.
//!
//! Owner-only installation always refuses. The owned-worker path installs the
//! platform policy and verified inherited resource limits before issuing Ready.
//! Unsupported platform enforcement refuses without a fallback.

use super::snapshot::{OwnedSnapshot, WorkerSnapshot};
use super::worker::WorkerRole;
use crate::error::{Error, ExitCode};
use std::marker::PhantomData;
use std::rc::Rc;

pub struct Ready<'a> {
    snapshot: &'a WorkerSnapshot,
    _role: &'a WorkerRole,
    _limits: super::worker_policy::ProcessLimits,
    _private: (),
    // A future thread-scoped boundary must not be transferable to another thread.
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl<'a> Ready<'a> {
    pub(super) fn snapshot(&self) -> &'a WorkerSnapshot {
        self.snapshot
    }
}

/// An owner is not a worker role; parent-process installation always refuses.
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
    let limits = super::worker_policy::install(role, snapshot, cpu_seconds)?;
    Ok(Ready {
        snapshot,
        _role: role,
        _limits: limits,
        _private: (),
        _not_send_or_sync: PhantomData,
    })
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
