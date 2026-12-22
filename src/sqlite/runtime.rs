//! SQLite library identity. No database is opened by these queries.

use std::ffi::CStr;

const EXPECTED_VERSION: &str = "3.55.0";
const EXPECTED_VERSION_NUMBER: i32 = 3_055_000;
const MAX_COMPILE_OPTIONS: i32 = 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeIdentity {
    pub version: String,
    pub compile_options: Vec<String>,
}

/// Read linked-library metadata and refuse a version other than the pinned one.
/// This is an identity check, not a substitute for worker capability checks or
/// explicit disabling of extension loading on each connection.
pub fn identity() -> Result<RuntimeIdentity, &'static str> {
    // SQLite exposes immutable process-lifetime strings through these APIs.
    let (version_ptr, number) = unsafe {
        (
            libsqlite3_sys::sqlite3_libversion(),
            libsqlite3_sys::sqlite3_libversion_number(),
        )
    };
    if version_ptr.is_null() {
        return Err("SQLite library version unavailable");
    }
    let version = unsafe { CStr::from_ptr(version_ptr) }
        .to_str()
        .map_err(|_| "invalid SQLite version")?;
    if version != EXPECTED_VERSION || number != EXPECTED_VERSION_NUMBER {
        return Err("linked SQLite library version does not match the pinned version");
    }
    let mut options = Vec::new();
    for index in 0..=MAX_COMPILE_OPTIONS {
        let ptr = unsafe { libsqlite3_sys::sqlite3_compileoption_get(index) };
        if ptr.is_null() {
            if options.is_empty() {
                return Err("SQLite compile options unavailable");
            }
            options.sort_unstable();
            if options.windows(2).any(|w| w[0] == w[1]) {
                return Err("duplicate SQLite compile options");
            }
            return Ok(RuntimeIdentity {
                version: version.to_owned(),
                compile_options: options,
            });
        }
        if index == MAX_COMPILE_OPTIONS {
            return Err("SQLite compile option count exceeds limit");
        }
        let option = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map_err(|_| "invalid SQLite compile option")?;
        if option.len() > 512 {
            return Err("SQLite compile option exceeds limit");
        }
        options.push(option.to_owned());
    }
    Err("SQLite compile option count exceeds limit")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_library_reports_version_and_build_options() {
        let info = identity().unwrap();
        assert_eq!(info.version, "3.55.0");
        assert!(info.compile_options.iter().any(|v| v == "THREADSAFE=1"));
        assert!(info.compile_options.iter().any(|v| v == "ENABLE_API_ARMOR"));
        assert!(info.compile_options.windows(2).all(|w| w[0] < w[1]));
    }
}
