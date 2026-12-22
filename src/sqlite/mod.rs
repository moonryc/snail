//! Foundations for a future SQLite backend. This module does not enable execution.

pub mod authorization;
pub(crate) mod input_policy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod worker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod worker_policy;

/// Handle only the private owned-worker invocation, before ordinary CLI parsing.
pub fn worker_dispatch() -> Option<u8> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        worker::dispatch()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--_sqlite-worker")) {
            eprintln!("snail: SQLite worker is not supported on this platform");
            Some(crate::error::ExitCode::Unsupported as u8)
        } else {
            None
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod boundary;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod connection;
pub mod options;
pub mod parameters;
pub mod resources;
pub mod result;
pub mod runtime;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod snapshot;
pub mod source;
pub mod syntax;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod uri;

// Semantic/catalog foundation; user-query execution is not wired yet.
#[allow(dead_code)]
pub(crate) mod admission;

pub(crate) fn unavailable() -> crate::error::Error {
    crate::error::Error::new(
        crate::error::ExitCode::Unsupported,
        "SQLite execution is not supported",
    )
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod worker_policy_contract {
    #[test]
    fn cpu_allowance_has_the_shared_precise_ceiling() {
        assert_eq!(super::worker_policy::CPU_SECONDS_MAX, 60);
    }
}
