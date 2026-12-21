//! Best-effort cleanup of inherited per-run process markers, including setsid children.
use crate::error::{Error, ExitCode};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub(super) const MARKER: &str = "SNAIL_QUERY_COUNT_RUN_TOKEN";
fn unavailable(reason: &str) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, reason)
}
#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
    fn getuid() -> u32;
}

pub(super) fn marker() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| unavailable("process-marker randomness unavailable"))?;
    let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    processes(&token)?; // Refuse before launching the test if inspection is unavailable.
    Ok(token)
}
#[cfg(unix)]
fn processes(token: &str) -> Result<Vec<u32>, Error> {
    // Inspect only this user's processes. Full command/environment text is never
    // retained or reported; only PIDs with an exact random marker are returned.
    let uid = unsafe { getuid() }.to_string();
    let output = Command::new("/bin/ps")
        .args(["eww", "-U", &uid, "-o", "pid=,command="])
        .env_clear()
        .env("LANG", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|_| unavailable("trusted-test process inspection unavailable"))?;
    if !output.status.success() {
        return Err(unavailable("trusted-test process inspection unavailable"));
    }
    let expected = format!("{MARKER}={token}");
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            (pid > 1 && pid != std::process::id() && fields.any(|field| field == expected))
                .then_some(pid)
        })
        .collect())
}
#[cfg(not(unix))]
fn processes(_: &str) -> Result<Vec<u32>, Error> {
    Err(unavailable("trusted-test process inspection unavailable"))
}

pub(super) struct Process {
    pub child: Child,
    token: String,
    copy: PathBuf,
    cleaned: bool,
}
impl Process {
    pub fn new(child: Child, token: String, copy: &Path) -> Self {
        Self {
            child,
            token,
            copy: copy.into(),
            cleaned: false,
        }
    }
    pub fn cleanup(&mut self) -> Result<Vec<u32>, Error> {
        if self.cleaned {
            return Ok(Vec::new());
        }
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.child.id()) {
            // The child was launched in its own process group.
            unsafe {
                kill(-pid, 9);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut killed = BTreeSet::new();
        // Re-scan after each kill to discover children forked during inspection.
        // This is bounded discovery, not an unbounded wait for process exit.
        for _ in 0..5 {
            let pids = processes(&self.token)?;
            if pids.is_empty() {
                self.cleaned = true;
                let pids = killed.into_iter().collect::<Vec<_>>();
                if !pids.is_empty() {
                    eprintln!("snail: killed detached test processes: {pids:?}");
                }
                std::fs::write(
                    self.copy.join(".snail-process-cleanup.json"),
                    serde_json::to_vec(&pids).unwrap(),
                )
                .map_err(|_| unavailable("cannot record test-process cleanup"))?;
                return Ok(pids);
            }
            for pid in pids {
                // Reconfirm the marker immediately before signalling a PID; never
                // kill a process based only on its parent PID or executable name.
                if !processes(&self.token)?.contains(&pid) {
                    continue;
                }
                #[cfg(unix)]
                if let Ok(raw) = i32::try_from(pid) {
                    if unsafe { kill(raw, 9) } != 0
                        && std::io::Error::last_os_error().raw_os_error() != Some(3)
                    {
                        return Err(unavailable("cannot terminate marked test process"));
                    }
                    killed.insert(pid);
                }
            }
        }
        Err(unavailable("marked test-process cleanup incomplete"))
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("snail: {}", error.message);
        }
    }
}
