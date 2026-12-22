//! Unforgeable readiness capability for a future owned SQLite worker.
//!
//! No supported OS boundary has been implemented here yet. Consequently this
//! module cannot currently issue a token, and the SQLite connection layer is
//! unreachable through safe code. A future implementation may construct a token
//! only after installing and verifying the documented per-worker capabilities.

use super::snapshot::OwnedSnapshot;

pub struct Ready<'a> {
    snapshot: &'a OwnedSnapshot,
    _private: (),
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
