//! Owned SQLite worker bootstrap. Database access requires a separate OS token.
use super::snapshot::{SnapshotDescriptor, WorkerSnapshot};
use crate::error::{Error, ExitCode};
use std::ffi::OsStr;
use std::io::{BufRead, Read};
use std::marker::PhantomData;
use std::rc::Rc;

const FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct LaunchIdentity {
    child_pid: u32,
    parent_pid: u32,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Bootstrap {
    launch: LaunchIdentity,
    snapshot: SnapshotDescriptor,
    cpu_seconds: u64,
}

/// Only the private worker entry constructs this non-transferable role.
pub(super) struct WorkerRole {
    launch: LaunchIdentity,
    _thread: PhantomData<Rc<()>>,
}

fn unsupported(message: &'static str) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
fn unavailable(message: &'static str) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}

fn check_identity(expected: &LaunchIdentity, child: u32, parent: u32) -> Result<(), Error> {
    if expected.child_pid == 0
        || expected.parent_pid == 0
        || expected.child_pid == expected.parent_pid
        || expected.child_pid != child
        || expected.parent_pid != parent
    {
        return Err(unsupported("SQLite worker launch identity changed"));
    }
    Ok(())
}

fn actual_parent() -> Result<u32, Error> {
    // getppid has no pointer arguments and does not change process state.
    u32::try_from(unsafe { libc::getppid() })
        .map_err(|_| unavailable("cannot inspect SQLite worker parent"))
}

#[cfg(target_os = "macos")]
fn check_single_thread() -> Result<(), Error> {
    let pid =
        i32::try_from(std::process::id()).map_err(|_| unavailable("invalid SQLite worker PID"))?;
    let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>())
        .map_err(|_| unavailable("cannot inspect SQLite worker threads"))?;
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    // SAFETY: the kernel fills a valid fixed-size libc structure. Read it only
    // when the returned byte count exactly matches its complete native layout.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes != size {
        return Err(unavailable("cannot inspect SQLite worker threads"));
    }
    if unsafe { info.assume_init() }.pti_threadnum != 1 {
        return Err(unsupported("SQLite worker must have exactly one thread"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_single_thread() -> Result<(), Error> {
    let tasks = std::fs::read_dir("/proc/self/task")
        .map_err(|_| unavailable("cannot inspect SQLite worker threads"))?;
    let mut count = 0;
    for task in tasks.take(2) {
        task.map_err(|_| unavailable("cannot inspect SQLite worker threads"))?;
        count += 1;
    }
    if count != 1 {
        return Err(unsupported("SQLite worker must have exactly one thread"));
    }
    Ok(())
}

fn isolated_arguments() -> bool {
    let mut args = std::env::args_os();
    args.next();
    args.next().as_deref() == Some(OsStr::new("--_sqlite-worker")) && args.next().is_none()
}

// This constructor stays private to worker entry, never an exposed test helper.
fn enter(launch: LaunchIdentity) -> Result<WorkerRole, Error> {
    if !isolated_arguments() {
        return Err(unsupported("SQLite worker requires an isolated launch"));
    }
    check_identity(&launch, std::process::id(), actual_parent()?)?;
    check_single_thread()?;
    Ok(WorkerRole {
        launch,
        _thread: PhantomData,
    })
}

impl WorkerRole {
    pub(super) fn recheck(&self) -> Result<(), Error> {
        check_identity(&self.launch, std::process::id(), actual_parent()?)?;
        check_single_thread()
    }
}

fn read_bootstrap(input: &mut impl BufRead) -> Result<Bootstrap, Error> {
    let mut bytes = Vec::new();
    input
        .take((FRAME_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| Error::invalid("cannot read SQLite worker bootstrap record"))?;
    if bytes.len() > FRAME_BYTES || bytes.last() != Some(&b'\n') {
        return Err(Error::invalid("invalid SQLite worker bootstrap frame"));
    }
    let plan: Bootstrap = serde_json::from_slice(&bytes)
        .map_err(|_| Error::invalid("invalid SQLite worker bootstrap record"))?;
    if !(1..=super::worker_policy::CPU_SECONDS_MAX).contains(&plan.cpu_seconds) {
        return Err(Error::invalid("invalid SQLite worker CPU allowance"));
    }
    Ok(plan)
}

fn run() -> Result<(), Error> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let plan = read_bootstrap(&mut input)?;
    let role = enter(plan.launch)?;
    let snapshot = WorkerSnapshot::open_verified(&plan.snapshot).map_err(unsupported)?;
    let _ready = super::boundary::install_worker(&role, &snapshot, plan.cpu_seconds)?;
    Err(unavailable("SQLite execution is not available"))
}

pub(super) fn dispatch() -> Option<u8> {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new("--_sqlite-worker")) {
        return None;
    }
    let result = if isolated_arguments() {
        run()
    } else {
        Err(unsupported("SQLite worker requires an isolated launch"))
    };
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("snail: {error}");
            error.code as u8
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launch_identity_is_exact() {
        let expected = LaunchIdentity {
            child_pid: 42,
            parent_pid: 7,
        };
        assert!(check_identity(&expected, 42, 7).is_ok());
        assert!(check_identity(&expected, 43, 7).is_err());
        assert!(check_identity(&expected, 42, 8).is_err());
        let invalid = LaunchIdentity {
            child_pid: 0,
            parent_pid: 7,
        };
        assert!(check_identity(&invalid, 0, 7).is_err());
        let invalid = LaunchIdentity {
            child_pid: 7,
            parent_pid: 7,
        };
        assert!(check_identity(&invalid, 7, 7).is_err());
    }
    #[test]
    fn harness_cannot_enter_the_worker_role() {
        let result = enter(LaunchIdentity {
            child_pid: std::process::id(),
            parent_pid: actual_parent().unwrap(),
        });
        assert!(matches!(result, Err(error) if matches!(error.code, ExitCode::Unsupported)));
    }
    #[test]
    fn incomplete_or_invalid_bootstrap_is_refused() {
        for bytes in [b"null\n".as_slice(), b"{}\n", b"{}"] {
            assert!(read_bootstrap(&mut std::io::Cursor::new(bytes)).is_err());
        }
    }
}
