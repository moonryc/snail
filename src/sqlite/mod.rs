//! SQLite backend: owned read-only workers over a private template snapshot.
//! Execution is enabled on macOS only; other platforms fail closed.

pub mod authorization;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod input_policy;
#[cfg(target_os = "macos")]
pub(crate) mod worker;
#[cfg(target_os = "macos")]
mod worker_policy;

/// Handle only the private owned-worker invocation, before ordinary CLI parsing.
pub fn worker_dispatch() -> Option<u8> {
    #[cfg(target_os = "macos")]
    {
        worker::dispatch()
    }
    #[cfg(not(target_os = "macos"))]
    {
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--_sqlite-worker")) {
            eprintln!("snail: SQLite worker is not supported on this platform");
            Some(crate::error::ExitCode::Unsupported as u8)
        } else {
            None
        }
    }
}
#[cfg(target_os = "macos")]
pub mod boundary;
#[cfg(target_os = "macos")]
pub mod connection;
pub mod options;
pub mod parameters;
pub mod resources;
pub mod result;
pub mod runtime;
#[cfg(target_os = "macos")]
pub mod snapshot;
pub mod source;
pub mod syntax;
#[cfg(target_os = "macos")]
mod uri;

// Statement admission; its catalog constructor runs only in the macOS worker.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod admission;

#[cfg(all(test, target_os = "macos"))]
mod worker_policy_contract {
    #[test]
    fn cpu_allowance_has_the_shared_precise_ceiling() {
        assert_eq!(super::worker_policy::CPU_SECONDS_MAX, 60);
    }
}
