//! Foundations for a future SQLite backend. This module does not enable execution.

pub mod authorization;
pub(crate) mod input_policy;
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

// Unwired until trusted, snapshot-bound schema introspection is implemented.
#[allow(dead_code)]
pub(crate) mod admission;

pub(crate) fn unavailable() -> crate::error::Error {
    crate::error::Error::new(
        crate::error::ExitCode::Unsupported,
        "SQLite execution is not supported",
    )
}
