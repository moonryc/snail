//! OS policy for an already identified, single-threaded owned worker.
use super::snapshot::WorkerSnapshot;
use super::worker::WorkerRole;
use crate::error::{Error, ExitCode};

pub(super) const CPU_SECONDS_MAX: u64 = 60;

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct ProcessLimits {
    cpu_seconds: u64,
    core_bytes: u64,
    file_bytes: u64,
    descriptors: u64,
    address_space_bytes: Option<u64>,
}

fn unavailable(message: &'static str) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}
fn as_u64<T: Into<u64>>(value: T) -> u64 {
    value.into()
}
fn bounded(current: &libc::rlimit, requested: libc::rlim_t) -> libc::rlimit {
    let value = requested.min(current.rlim_cur).min(current.rlim_max);
    libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    }
}
fn tighten(
    requested: libc::rlim_t,
    read: impl Fn(&mut libc::rlimit) -> libc::c_int,
    write: impl Fn(&libc::rlimit) -> libc::c_int,
) -> Result<u64, Error> {
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if read(&mut current) != 0 {
        return Err(unavailable("cannot inspect SQLite worker resource limit"));
    }
    let desired = bounded(&current, requested);
    if write(&desired) != 0
        || read(&mut current) != 0
        || current.rlim_cur != desired.rlim_cur
        || current.rlim_max != desired.rlim_max
    {
        return Err(unavailable("cannot verify SQLite worker resource limit"));
    }
    Ok(as_u64(desired.rlim_cur))
}

fn limits(role: &WorkerRole, cpu_seconds: u64) -> Result<ProcessLimits, Error> {
    role.recheck()?;
    if !(1..=CPU_SECONDS_MAX).contains(&cpu_seconds) {
        return Err(Error::invalid("invalid SQLite worker CPU allowance"));
    }
    // SAFETY: every closure passes a live native rlimit structure to the
    // matching libc interface. This function is reachable only with WorkerRole.
    let requested = u8::try_from(cpu_seconds)
        .map_err(|_| Error::invalid("invalid SQLite worker CPU allowance"))?;
    let cpu = tighten(
        requested.into(),
        |value| unsafe { libc::getrlimit(libc::RLIMIT_CPU, value) },
        |value| unsafe { libc::setrlimit(libc::RLIMIT_CPU, value) },
    )?;
    if cpu == 0 {
        return Err(unavailable("inherited SQLite CPU limit is exhausted"));
    }
    let core = tighten(
        0,
        |value| unsafe { libc::getrlimit(libc::RLIMIT_CORE, value) },
        |value| unsafe { libc::setrlimit(libc::RLIMIT_CORE, value) },
    )?;
    let file = tighten(
        0,
        |value| unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, value) },
        |value| unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, value) },
    )?;
    let descriptors = tighten(
        64,
        |value| unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, value) },
        |value| unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, value) },
    )?;
    if descriptors < 16 {
        return Err(unavailable(
            "inherited SQLite descriptor limit is too small",
        ));
    }
    #[cfg(target_os = "linux")]
    let address_space_bytes = Some(tighten(
        512 * 1024 * 1024,
        |value| unsafe { libc::getrlimit(libc::RLIMIT_AS, value) },
        |value| unsafe { libc::setrlimit(libc::RLIMIT_AS, value) },
    )?);
    // macOS does not offer a dependable hard RSS bound through RLIMIT_AS.
    #[cfg(target_os = "macos")]
    let address_space_bytes = None;
    Ok(ProcessLimits {
        cpu_seconds: cpu,
        core_bytes: core,
        file_bytes: file,
        descriptors,
        address_space_bytes,
    })
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::collections::BTreeSet;
    use std::ffi::{CStr, CString, c_char, c_int};
    use std::path::Path;

    fn quote(path: &Path) -> Result<String, Error> {
        let text = path.to_str().ok_or_else(|| {
            Error::new(
                ExitCode::Unsupported,
                "SQLite worker policy requires UTF-8 paths",
            )
        })?;
        if text.chars().any(char::is_control) {
            return Err(Error::new(
                ExitCode::Unsupported,
                "SQLite worker path cannot be represented in the OS policy",
            ));
        }
        let mut result = String::from("\"");
        for ch in text.chars() {
            if matches!(ch, '\\' | '"') {
                result.push('\\');
            }
            result.push(ch);
        }
        result.push('"');
        Ok(result)
    }

    pub(super) fn profile(path: &Path) -> Result<String, Error> {
        if !path.is_absolute()
            || path.file_name() != Some(std::ffi::OsStr::new("snapshot.db"))
            || path.ancestors().count() > 128
        {
            return Err(Error::new(
                ExitCode::Unsupported,
                "invalid SQLite worker policy path",
            ));
        }
        let directory = path.parent().ok_or_else(|| {
            Error::new(
                ExitCode::Unsupported,
                "invalid SQLite worker snapshot directory",
            )
        })?;
        let file = quote(path)?;
        let dir = quote(directory)?;
        let mut result = String::from(
            "(version 1)\n(deny default)\n(deny network*)\n(deny process-exec)\n(deny process-fork)\n(deny signal)\n(allow sysctl-read)\n(allow process-info* (target self))\n(allow file-read* (literal \"/dev/null\") (literal \"/dev/urandom\") (subpath \"/System/Library\") (subpath \"/usr/lib\"))\n(allow file-map-executable (subpath \"/System/Library\") (subpath \"/usr/lib\"))\n",
        );
        result.push_str(&format!(
            "(allow file-read-data (literal {file}) (literal {dir}))\n"
        ));
        result.push_str(&format!("(allow file-read-metadata (subpath {dir})"));
        let mut ancestors: BTreeSet<_> = directory.ancestors().collect();
        ancestors.extend([Path::new("/dev"), Path::new("/System"), Path::new("/usr")]);
        for parent in ancestors {
            result.push_str(&format!(" (literal {})", quote(parent)?));
        }
        result.push_str(")\n");
        if result.len() > 256 * 1024 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "SQLite worker OS policy is too large",
            ));
        }
        Ok(result)
    }

    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(error: *mut c_char);
    }
    pub(super) fn install(profile: &str) -> Result<(), Error> {
        let profile =
            CString::new(profile).map_err(|_| unavailable("invalid SQLite worker OS policy"))?;
        let mut error = std::ptr::null_mut();
        // SAFETY: the profile is NUL-terminated and error is a writable pointer.
        // The caller proved the owned-worker role before reaching this function.
        let status = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
        let detail = if error.is_null() {
            String::new()
        } else {
            // SAFETY: the SDK owns this NUL-terminated diagnostic until freed.
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        if !error.is_null() {
            // SAFETY: this pointer came from sandbox_init and is freed once.
            unsafe {
                sandbox_free_error(error);
            }
        }
        if status != 0 {
            return Err(Error::new(
                ExitCode::RuntimeUnavailable,
                format!("cannot install SQLite worker OS policy: {detail}"),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn profile_encodes_narrow_read_grants_and_quotes_paths() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("quoted\"\\ name").join("snapshot.db");
            let profile = profile(&path).unwrap();
            assert!(profile.contains(&format!("(literal {})", quote(&path).unwrap())));
            assert!(profile.contains("(deny network*)"));
            assert!(!profile.contains("allow file-write"));
            assert!(!profile.contains("allow process-exec"));
            assert_eq!(quote(Path::new("a\"\\b")).unwrap(), "\"a\\\"\\\\b\"");
            assert!(quote(Path::new("bad\npath")).is_err());
        }
    }
}

pub(super) fn install(
    role: &WorkerRole,
    snapshot: &WorkerSnapshot,
    cpu_seconds: u64,
) -> Result<ProcessLimits, Error> {
    role.recheck()?;
    snapshot
        .validate()
        .map_err(|message| Error::new(ExitCode::Unsupported, message))?;
    #[cfg(target_os = "macos")]
    {
        let profile = platform::profile(snapshot.path())?;
        let installed = limits(role, cpu_seconds)?;
        platform::install(&profile)?;
        snapshot.validate().map_err(unavailable)?;
        role.recheck()?;
        Ok(installed)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = cpu_seconds;
        Err(unavailable(
            "SQLite worker capability enforcement is unavailable on this kernel",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resource_bounds_never_raise_inherited_limits() {
        let current = libc::rlimit {
            rlim_cur: 7,
            rlim_max: 12,
        };
        for requested in [0, 3, 7, 9, libc::RLIM_INFINITY] {
            let result = bounded(&current, requested);
            assert!(result.rlim_cur <= current.rlim_cur);
            assert!(result.rlim_max <= current.rlim_max);
            assert!(result.rlim_cur <= result.rlim_max);
        }
    }
}
