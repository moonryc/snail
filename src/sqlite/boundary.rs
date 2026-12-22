//! Unforgeable readiness capability for a future owned SQLite worker.
//!
//! No supported OS boundary has been implemented here yet. Consequently this
//! module cannot currently issue a token, and the SQLite connection layer is
//! unreachable through safe code. A future implementation may construct a token
//! only after installing and verifying the documented per-worker capabilities.

use super::snapshot::OwnedSnapshot;
use std::marker::PhantomData;
use std::rc::Rc;

pub struct Ready<'a> {
    snapshot: &'a OwnedSnapshot,
    _private: (),
    // A future thread-scoped boundary must not be transferable to another thread.
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl<'a> Ready<'a> {
    pub(super) fn snapshot(&self) -> &'a OwnedSnapshot {
        self.snapshot
    }
}

/// Fail closed until the platform worker boundary is implemented and verified.
pub fn install(_snapshot: &OwnedSnapshot) -> Result<Ready<'_>, &'static str> {
    Err("SQLite worker capability enforcement is unavailable")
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
