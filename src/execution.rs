//! Fail-closed Node/Seatbelt execution. The parent owns clocks, scheduling,
//! validation, selection, output limits, and process-group termination.
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
#[cfg(any(snail_python_native, target_os = "macos"))]
use sha2::Digest;

use crate::Mode;
use crate::error::{Error, ExitCode};
use crate::manifest::ParsedManifest;
use crate::report::{ExecutionDetails, Measurements, Report, StyleCheck, Workspace};
use crate::selection::{self, ConfidenceRange, Evaluation, Timing};

const HARNESS: &str = include_str!("harness.cjs");
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const REQUEST_CAP: Duration = Duration::from_millis(1200);

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}

struct RunDirectory(PathBuf);
impl RunDirectory {
    fn create(root: &Path) -> Result<Self, Error> {
        for n in 0..100 {
            let path = root.join(format!(".snail-run-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(Error::internal("cannot create execution directory", e)),
            }
        }
        Err(Error::new(
            ExitCode::Internal,
            "cannot allocate execution directory",
        ))
    }
}
impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn find_node() -> Result<PathBuf, Error> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|p| p.join("node"))
        .find(|p| p.is_file())
        .and_then(|p| fs::canonicalize(p).ok())
        .ok_or_else(|| {
            unavailable(format!(
                "node not found on PATH (searched: {})",
                std::env::split_paths(&path).count()
            ))
        })
}

/// Seatbelt is the network boundary; Node's permission model is a second,
/// independent filesystem/process boundary. There is no unsandboxed fallback.
fn profile(node: &Path, reads: &[&Path], write: Option<&Path>) -> String {
    let literal = |p: &Path| format!("(literal {})", json!(p.to_string_lossy()));
    let mut p = format!(
        "(version 1)\n(deny default)\n(deny network*)\n(allow process-exec {})\n(allow sysctl-read)\n(allow file-read* {}",
        literal(node),
        literal(node)
    );
    for path in reads {
        p.push_str(&format!(" {}", literal(path)));
    }
    p.push_str(" (literal \"/\") (literal \"/dev/null\") (literal \"/dev/urandom\") (literal \"/dev/random\") (subpath \"/System/Library\") (subpath \"/usr/lib\") (subpath \"/usr/share/zoneinfo\") (subpath \"/private/var/db/timezone\"))\n");
    let metadata: std::collections::BTreeSet<_> = std::iter::once(node)
        .chain(reads.iter().copied())
        .flat_map(Path::ancestors)
        .collect();
    p.push_str("(allow file-read-metadata");
    for ancestor in metadata {
        p.push_str(&format!(" {}", literal(ancestor)));
    }
    p.push_str(")\n");
    if let Some(root) = write {
        p.push_str(&format!(
            "(allow file-read* (subpath {}))\n(allow file-write* (subpath {}))\n",
            json!(root.to_string_lossy()),
            json!(root.to_string_lossy())
        ));
    }
    p
}

fn command(node: &Path, profile_path: &Path, cwd: &Path) -> Command {
    let mut c = Command::new("/usr/bin/sandbox-exec");
    c.arg("-f")
        .arg(profile_path)
        .arg(node)
        .args([
            "--permission",
            "--no-warnings",
            "--experimental-vm-modules",
            "--max-old-space-size=192",
            "--disable-proto=throw",
        ])
        .current_dir(cwd)
        .env_clear()
        .env("TZ", "UTC")
        .env("LANG", "en_US.UTF-8")
        .env("HOME", cwd)
        .env("TMPDIR", cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
fn group_signal(child: &Child, signal: i32) -> Result<(), String> {
    #[cfg(unix)]
    {
        let pid = i32::try_from(child.id()).map_err(|_| "invalid child process ID")?;
        // SAFETY: kill takes integers only; the negative ID selects this owned
        // child's process group, established by CommandExt::process_group(0).
        if unsafe { kill(-pid, signal) } != 0 {
            return Err(format!(
                "cannot signal worker: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (child, signal);
        Err("process groups unavailable".to_owned())
    }
}

#[derive(Debug)]
enum ExecutionFailure {
    Budget(String),
    Error(String),
    Mismatch {
        reason: String,
        diagnostic: Option<String>,
    },
}
impl ExecutionFailure {
    fn with_context(self, format: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Budget(reason) => Self::Budget(format(reason)),
            Self::Error(reason) => Self::Error(format(reason)),
            Self::Mismatch { reason, diagnostic } => Self::Mismatch {
                reason: format(reason),
                diagnostic,
            },
        }
    }
    fn into_reason(self) -> String {
        match self {
            Self::Budget(reason) | Self::Error(reason) | Self::Mismatch { reason, .. } => reason,
        }
    }
}
impl From<String> for ExecutionFailure {
    fn from(reason: String) -> Self {
        Self::Error(reason)
    }
}
impl From<&str> for ExecutionFailure {
    fn from(reason: &str) -> Self {
        Self::Error(reason.to_owned())
    }
}

enum ReplyFailure {
    Observed(ExecutionFailure),
    WaitExpired { request_cap: bool, reason: String },
}

struct Worker {
    child: Child,
    input: ChildStdin,
    responses: Receiver<Result<Value, String>>,
    pending_nonce: Arc<Mutex<Option<String>>>,
    reader_failure: Arc<OnceLock<String>>,
    terminating: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
    request_cap: Duration,
    unresolved_name: Arc<AtomicBool>,
    // Why a request ended without a reply: TIMEOUT_NONE, TIMEOUT_REQUEST
    // (the wait ended at `request_cap`, not the shared deadline) or
    // TIMEOUT_CPU (the worker was killed by its CPU-time limit).
    timeout_kind: Arc<AtomicU8>,
    // One bounded, nonce-authenticated progress slot, never an expanding queue.
    last_progress: Arc<Mutex<Option<String>>>,
    trace: Option<crate::timing_trace::Actor>,
}
impl Worker {
    fn spawn(mut c: Command) -> Result<Self, String> {
        let mut child = c
            .spawn()
            .map_err(|e| format!("cannot start sandbox: {e}"))?;
        let input = child.stdin.take().ok_or("missing child stdin")?;
        let output = child.stdout.take().ok_or("missing child stdout")?;
        let (tx, responses) = mpsc::sync_channel(2);
        let pending_nonce = Arc::new(Mutex::new(None::<String>));
        let reader_failure = Arc::new(OnceLock::new());
        let terminating = Arc::new(AtomicBool::new(false));
        let expected = Arc::clone(&pending_nonce);
        let failure = Arc::clone(&reader_failure);
        let parent_terminating = Arc::clone(&terminating);
        let last_progress = Arc::new(Mutex::new(None));
        let progress = Arc::clone(&last_progress);
        let reader = thread::spawn(move || {
            let mut authenticated = false;
            let mut startup_reply_seen = false;
            let mut reader = BufReader::new(output);
            loop {
                // Take bounds allocation even if hostile code floods stdout
                // without a newline. The parent kills the group on this error.
                let mut bytes = Vec::new();
                let read = reader
                    .by_ref()
                    .take((MAX_RESPONSE + 1) as u64)
                    .read_until(b'\n', &mut bytes);
                let mut result = match read {
                    Ok(0) if parent_terminating.load(Ordering::SeqCst) => break,
                    Ok(0) => Err(EXITED_UNEXPECTEDLY.to_owned()),
                    Ok(_) if bytes.len() > MAX_RESPONSE => {
                        Err("worker response exceeded 8 MiB".to_owned())
                    }
                    Ok(_) if bytes.last() != Some(&b'\n') => {
                        if parent_terminating.load(Ordering::SeqCst)
                            && (!startup_reply_seen || expected.lock().unwrap().is_some())
                        {
                            break;
                        }
                        Err("invalid worker protocol: incomplete frame".into())
                    }
                    Ok(_) => serde_json::from_slice::<Value>(&bytes)
                        .map_err(|_| "invalid worker protocol".to_owned()),
                    Err(e) => Err(format!("cannot read worker: {e}")),
                };
                if let Ok(value) = &result {
                    let mut nonce = expected.lock().unwrap();
                    if nonce.is_some() {
                        authenticated = true;
                    }
                    if authenticated {
                        if nonce.as_deref().is_none()
                            || value.get("nonce").and_then(Value::as_str) != nonce.as_deref()
                        {
                            result =
                                Err("protocol integrity: unsolicited or wrong-nonce reply"
                                    .to_owned());
                        } else if value["op"] != "progress" {
                            *nonce = None;
                        }
                    } else if startup_reply_seen {
                        result = Err("protocol integrity: unsolicited startup reply".into());
                    } else {
                        startup_reply_seen = true;
                    }
                }
                if let Ok(value) = &result
                    && value["op"] == "progress"
                {
                    if !authenticated
                        || value.as_object().is_none_or(|o| o.len() != 4)
                        || value["case"].as_str().is_none_or(|s| s.len() > 100)
                        || !(value["size_index"].is_null()
                            || value["size_index"].as_u64().is_some_and(|i| i < 3))
                    {
                        result = Err("protocol integrity: invalid progress".to_owned());
                    } else {
                        *progress.lock().unwrap() = Some(format!(
                            "size index {}, case {}",
                            value["size_index"]
                                .as_u64()
                                .map_or_else(|| "n/a".to_owned(), |i| i.to_string()),
                            value["case"].as_str().unwrap()
                        ));
                        continue;
                    }
                }
                let failed = result.is_err();
                if let Err(reason) = &result {
                    let _ = failure.set(reason.clone());
                }
                // A flood cannot block the reader or accumulate unbounded frames.
                if tx.try_send(result).is_err() {
                    let _ = failure.set("protocol integrity: unsolicited trailing reply".into());
                    break;
                }
                if failed {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            responses,
            pending_nonce,
            reader_failure,
            terminating,
            reader: Some(reader),
            request_cap: REQUEST_CAP,
            unresolved_name: Arc::new(AtomicBool::new(false)),
            timeout_kind: Arc::new(AtomicU8::new(TIMEOUT_NONE)),
            last_progress,
            trace: None,
        })
    }
    fn receive(&mut self, deadline: Instant) -> Result<Value, String> {
        self.receive_typed(deadline)
            .map_err(ExecutionFailure::into_reason)
    }
    fn receive_typed(&mut self, deadline: Instant) -> Result<Value, ExecutionFailure> {
        let result = self.wait_for_reply(deadline);
        self.complete_reply(result, None, Ok(()))
    }
    fn wait_for_reply(&mut self, deadline: Instant) -> Result<Value, ReplyFailure> {
        let budget = deadline.saturating_duration_since(Instant::now());
        let remaining = budget.min(self.request_cap);
        let received = match self.responses.recv_timeout(remaining) {
            Ok(received) => received,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let request_cap = self.request_cap < budget;
                let reason = if request_cap {
                    format!(
                        "sandbox worker wall-clock timeout ({} ms request timeout)",
                        self.request_cap.as_millis()
                    )
                } else if remaining.is_zero() {
                    "evaluation wall-clock budget exhausted".into()
                } else {
                    "sandbox worker wall-clock timeout (evaluation budget)".into()
                };
                return Err(ReplyFailure::WaitExpired {
                    request_cap,
                    reason,
                });
            }
            // The reader stopped (EOF, protocol error or flood): never a timeout.
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self
                .reader_failure
                .get()
                .cloned()
                .unwrap_or_else(|| EXITED_UNEXPECTEDLY.to_owned())),
        };
        received.map_err(|reason| {
            let reason = if reason == EXITED_UNEXPECTEDLY {
                self.exit_reason()
            } else {
                reason
            };
            ReplyFailure::Observed(reason.into())
        })
    }
    fn complete_reply(
        &mut self,
        result: Result<Value, ReplyFailure>,
        request: Option<&Value>,
        stopped: Result<(), String>,
    ) -> Result<Value, ExecutionFailure> {
        self.complete_reply_checked(result, request, stopped, None)
    }
    fn complete_reply_checked(
        &mut self,
        result: Result<Value, ReplyFailure>,
        request: Option<&Value>,
        stopped: Result<(), String>,
        expected: Option<(&str, &[Value])>,
    ) -> Result<Value, ExecutionFailure> {
        match result {
            Ok(value) => stopped.map(|()| value).map_err(Into::into),
            Err(ReplyFailure::Observed(failure)) => Err(failure),
            Err(ReplyFailure::WaitExpired {
                request_cap,
                reason,
            }) => {
                // STOP and the reply reader race with the wait. End this worker's
                // session and inspect the bounded queue before calling it a timeout.
                self.finish_after_wait(request, expected)?;
                stopped?;
                if request_cap {
                    self.timeout_kind.store(TIMEOUT_REQUEST, Ordering::SeqCst);
                    Err(reason.into())
                } else {
                    Err(ExecutionFailure::Budget(reason))
                }
            }
        }
    }
    /// Name a CPU-time-limit kill (SIGXCPU) instead of a generic exit.
    fn exit_reason(&mut self) -> String {
        // The reader saw EOF; the exit status follows within milliseconds.
        let end = Instant::now() + Duration::from_millis(250);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(5)),
                _ => break None,
            }
        };
        status.map_or_else(
            || "sandbox worker reply stream closed".to_owned(),
            |s| self.exited(s),
        )
    }
    fn exited(&self, status: ExitStatus) -> String {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if status.signal() == Some(libc::SIGXCPU) {
                self.timeout_kind.store(TIMEOUT_CPU, Ordering::SeqCst);
                return "sandbox worker killed by its CPU-time limit (SIGXCPU)".to_owned();
            }
        }
        let _ = status;
        EXITED_UNEXPECTEDLY.to_owned()
    }
    fn request(&mut self, request: Value, deadline: Instant) -> Result<Value, String> {
        self.request_typed(request, deadline)
            .map_err(ExecutionFailure::into_reason)
    }
    fn request_typed(
        &mut self,
        request: Value,
        deadline: Instant,
    ) -> Result<Value, ExecutionFailure> {
        self.request_typed_checked(request, deadline, None)
    }
    fn request_typed_checked(
        &mut self,
        mut request: Value,
        deadline: Instant,
        expected: Option<(&str, &[Value])>,
    ) -> Result<Value, ExecutionFailure> {
        if let Err(signal_error) = group_signal(&self.child, libc::SIGCONT) {
            let reason = match self.child.try_wait() {
                Ok(Some(status)) => self.exited(status),
                _ => signal_error,
            };
            return Err(reason.into());
        }
        if let Some(trace) = &self.trace {
            trace.record_worker_request(&request);
        }
        *self.last_progress.lock().unwrap() = None;
        let label = if request["op"] == "check" {
            "size index n/a, case initialization".to_owned()
        } else {
            format!(
                "size index {}, case batch:{}",
                request["index"], request["batch"]
            )
        };
        let result = self
            .send_request(&mut request)
            .map_err(ReplyFailure::Observed)
            .and_then(|started| {
                let response = self.wait_for_reply(deadline)?;
                let wall_us = started.elapsed().as_secs_f64() * 1_000_000.0;
                self.validate_reply(response, &request, Some(wall_us))
                    .map_err(ReplyFailure::Observed)
            });
        let stopped = group_signal(&self.child, libc::SIGSTOP);
        self.complete_reply_checked(result, Some(&request), stopped, expected)
            .map_err(|failure| {
                failure.with_context(|reason| {
                    format!(
                        "{}: {reason}",
                        self.last_progress
                            .lock()
                            .unwrap()
                            .as_deref()
                            .unwrap_or(&label)
                    )
                })
            })
    }
    fn request_checked(
        &mut self,
        request: Value,
        deadline: Instant,
        field: &'static str,
        expected: &[Value],
    ) -> Result<Value, ExecutionFailure> {
        self.request_typed_checked(request, deadline, Some((field, expected)))
    }
    fn send_request(&mut self, request: &mut Value) -> Result<Instant, ExecutionFailure> {
        if let Some(reason) = self.reader_failure.get() {
            return Err(if reason == EXITED_UNEXPECTEDLY {
                self.exit_reason().into()
            } else {
                reason.clone().into()
            });
        }
        if self.responses.try_recv().is_ok() {
            return Err("protocol integrity: extra reply".into());
        }
        let mut random = [0_u8; 16];
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|_| "cannot generate protocol nonce")?;
        let nonce: String = random.iter().map(|b| format!("{b:02x}")).collect();
        request["nonce"] = json!(nonce);
        *self.pending_nonce.lock().unwrap() = Some(nonce.clone());
        let mut bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let started = Instant::now();
        self.input
            .write_all(&bytes)
            .map_err(|e| format!("worker stdin closed: {e}"))?;
        Ok(started)
    }
    fn validate_reply(
        &self,
        response: Value,
        request: &Value,
        wall_us: Option<f64>,
    ) -> Result<Value, ExecutionFailure> {
        let op = request["op"].as_str().ok_or("invalid request op")?;
        if response["nonce"] != request["nonce"]
            || response["op"] != op
            || !response.is_object()
            || !response["unresolved_name"].is_boolean()
            || !response
                .get("violation")
                .is_some_and(|v| v.is_null() || v.is_string())
        {
            return Err("protocol integrity: malformed reply envelope".into());
        }
        let allowed: &[&str] = if response.get("error").is_some() {
            &["nonce", "op", "error", "violation", "unresolved_name"]
        } else {
            match op {
                "check" => &[
                    "nonce",
                    "op",
                    "checks",
                    "input_types",
                    "scaling",
                    "violation",
                    "unresolved_name",
                ],
                "diagnose" => &["nonce", "op", "length", "violation", "unresolved_name"],
                "inspect" => &[
                    "nonce",
                    "op",
                    "hash",
                    "leaf",
                    "violation",
                    "unresolved_name",
                ],
                "prepare" => &["nonce", "op", "prepared", "violation", "unresolved_name"],
                "oracle" => &["nonce", "op", "hashes", "violation", "unresolved_name"],
                "call" => &["nonce", "op", "us", "violation", "unresolved_name"],
                "sample" => &[
                    "nonce",
                    "op",
                    "us",
                    "total_us",
                    "hashes",
                    "violation",
                    "unresolved_name",
                ],
                "native_sample" => &[
                    "nonce",
                    "op",
                    "us",
                    "total_ns",
                    "phases_ns",
                    "violation",
                    "unresolved_name",
                ],
                "batch_result" => &["nonce", "op", "hashes", "violation", "unresolved_name"],
                "result" => &["nonce", "op", "hash", "violation", "unresolved_name"],
                _ => return Err("protocol integrity: unknown request op".into()),
            }
        };
        let object = response.as_object().unwrap();
        if object.len() != allowed.len() || allowed.iter().any(|key| !object.contains_key(*key)) {
            return Err("protocol integrity: unexpected reply fields".into());
        }
        if response["unresolved_name"].as_bool().unwrap() {
            self.unresolved_name.store(true, Ordering::Relaxed);
        }
        if let Some(error) = response.get("error") {
            return Err(error
                .as_str()
                .ok_or("protocol integrity: invalid error")?
                .into());
        }
        if let Some(violation) = response["violation"].as_str() {
            return Err(violation.into());
        }
        let valid = match op {
            "check" => {
                response["checks"].as_array().is_some_and(|xs| {
                    xs.iter().all(|v| {
                        v.as_object().is_some_and(|m| {
                            ["name", "kind", "hash", "preview", "detail"]
                                .iter()
                                .all(|key| m.contains_key(*key))
                                && match m.get("result_hash") {
                                    Some(hash) => {
                                        m.len() == 6
                                            && valid_hash(hash)
                                            && matches!(
                                                v["kind"].as_str(),
                                                Some("return" | "resolve")
                                            )
                                    }
                                    None => m.len() == 5,
                                }
                        }) && matches!(
                            v["kind"].as_str(),
                            Some("return" | "resolve" | "throw" | "reject" | "skipped")
                        ) && v["name"].is_string()
                            && valid_outcome_hash(&v["hash"])
                            && v["preview"]
                                .as_str()
                                .is_some_and(|s| s.chars().count() <= 160)
                            && (v["detail"].is_null() || v["detail"].is_array())
                    })
                }) && response["input_types"].is_array()
                    && response["scaling"].is_object()
            }
            "diagnose" => response["length"].as_u64().is_some(),
            "inspect" => {
                valid_hash(&response["hash"])
                    && (response["leaf"].is_null() || response["leaf"].is_object())
            }
            "prepare" => response["prepared"] == true,
            "oracle" | "batch_result" => response["hashes"].as_array().is_some_and(|xs| {
                Some(xs.len() as u64) == request["count"].as_u64()
                    && xs.iter().all(valid_outcome_hash)
            }),
            "result" => valid_outcome_hash(&response["hash"]),
            "sample" => {
                response["hashes"]
                    .as_array()
                    .is_some_and(|xs| !xs.is_empty() && xs.iter().all(valid_outcome_hash))
                    && response["us"]
                        .as_f64()
                        .is_some_and(|us| us.is_finite() && us > 0.0)
                    && response["total_us"].as_f64().is_some_and(|total| {
                        total.is_finite()
                            && total
                                >= response["us"].as_f64().unwrap_or(f64::INFINITY)
                                    * response["hashes"].as_array().map_or(0, Vec::len) as f64
                    })
            }
            "native_sample" => {
                response["us"]
                    .as_f64()
                    .is_some_and(|us| us.is_finite() && us > 0.0)
                    && request["count"].as_u64().is_some_and(|count| {
                        count > 0
                            && count <= 65_536
                            && response["total_ns"].as_u64().is_some_and(|ns| {
                                ns as f64
                                    >= response["us"].as_f64().unwrap_or(f64::INFINITY)
                                        * count as f64
                                        * 1000.0
                            })
                    })
                    && response["phases_ns"].as_array().is_some_and(|phases| {
                        phases.len() == 3 && phases.iter().all(|phase| phase.as_u64().is_some())
                    })
            }
            "call" => response["us"]
                .as_f64()
                .is_some_and(|us| us.is_finite() && us > 0.0),
            _ => false,
        };
        if !valid {
            return Err("protocol integrity: invalid reply body".into());
        }
        if let Some(wall_us) = wall_us {
            if let Some(reason) = self
                .reader_failure
                .get()
                .filter(|s| *s != EXITED_UNEXPECTEDLY)
            {
                return Err(reason.clone().into());
            }
            if op == "call" {
                check_timing_integrity(response["us"].as_f64().unwrap(), wall_us)?;
            }
            if op == "sample" {
                check_timing_integrity(response["total_us"].as_f64().unwrap(), wall_us)?;
            }
            if op == "native_sample" {
                check_timing_integrity(
                    response["total_ns"].as_u64().unwrap() as f64 / 1000.0,
                    wall_us,
                )?;
            }
        }
        Ok(response)
    }
    fn stop(&mut self) -> Result<(), String> {
        let Some(reader) = self.reader.take() else {
            return Ok(());
        };
        let before = self.child.try_wait();
        // After this boundary, EOF alone cannot distinguish the parent's kill
        // from a concurrent stdout close. Leave already observed reader errors
        // intact and use the exit status to catch an independent child exit.
        self.terminating.store(true, Ordering::SeqCst);
        let signalled = group_signal(&self.child, libc::SIGKILL).is_ok();
        let killed = self.child.kill().is_ok();
        let waited = self.child.wait();
        reader.join().map_err(|_| "worker reply reader panicked")?;
        if let Some(status) = before.map_err(|e| format!("cannot inspect worker: {e}"))? {
            return Err(self.exited(status));
        }
        let status = waited.map_err(|e| format!("cannot wait for worker: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if (signalled || killed) && status.signal() == Some(libc::SIGKILL) {
                return Ok(());
            }
        }
        let _ = (signalled, killed);
        Err(self.exited(status))
    }
    fn finish_after_wait(
        &mut self,
        request: Option<&Value>,
        expected: Option<(&str, &[Value])>,
    ) -> Result<(), ExecutionFailure> {
        let exit = self.stop();
        // Never accept a success after expiry, but retain a whole error frame
        // (or malformed envelope), including one read during termination.
        for reply in self.responses.try_iter() {
            match (request, reply) {
                (Some(request), Ok(response)) => {
                    let response = self.validate_reply(response, request, None)?;
                    if let Some((field, expected)) = expected
                        && response[field].as_array().map(Vec::as_slice) != Some(expected)
                    {
                        return Err(ExecutionFailure::Mismatch {
                            reason: format!("late {field} correctness mismatch"),
                            diagnostic: None,
                        });
                    }
                }
                (None, Ok(response)) if response["ready"] != true => {
                    return Err(response["error"]
                        .as_str()
                        .unwrap_or("worker not ready")
                        .into());
                }
                _ => (),
            }
        }
        self.finish_result(exit).map_err(Into::into)
    }
    fn finish_result(&self, exit: Result<(), String>) -> Result<(), String> {
        match self.reader_failure.get() {
            // Prefer the child's exit reason (including SIGXCPU) if it is known.
            Some(reason) if reason == EXITED_UNEXPECTEDLY => {
                exit.and(Err("sandbox worker reply stream closed".into()))
            }
            Some(reason) => Err(reason.clone()),
            None => exit,
        }
    }
    fn finish(mut self) -> Result<(), String> {
        let exit = self.stop();
        self.finish_result(exit)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn post_check_reserve(primary: &[Duration], active: &[bool]) -> Duration {
    let total: f64 = primary
        .iter()
        .zip(active)
        .filter(|(_, active)| **active)
        .map(|(duration, _)| duration.as_secs_f64())
        .sum();
    Duration::from_secs_f64(total * 1.25 + 0.1)
}

fn sampling_cutoff(deadline: Instant, primary: &[Duration], active: &[bool]) -> Instant {
    deadline
        .checked_sub(post_check_reserve(primary, active) + Duration::from_millis(200))
        .unwrap_or(deadline)
}

const CHECKS_EXHAUSTED: &str = "quick budget reached: correctness checks consumed the budget; calibration and sampling never started";

const INTERPRETER_STARTUP_EXHAUSTED: &str =
    "quick budget exhausted during interpreter startup; use precise";

fn checks_budget_reason(exhausted: bool) -> Option<&'static str> {
    exhausted.then_some(CHECKS_EXHAUSTED)
}
fn pre_sampling_budget_reason(checks: bool, interpreter_startup: bool) -> Option<&'static str> {
    interpreter_startup
        .then_some(INTERPRETER_STARTUP_EXHAUSTED)
        .or_else(|| checks_budget_reason(checks))
}

pub(crate) const BASELINE_TIMEOUT: &str = "baseline_timeout";
const EXITED_UNEXPECTEDLY: &str = "sandbox worker exited unexpectedly";
const TIMEOUT_NONE: u8 = 0;
const TIMEOUT_REQUEST: u8 = 1;
const TIMEOUT_CPU: u8 = 2;

/// Lower bound on the calls in one correctness request (explicit, edge and
/// seeded cases in two time zones, plus at least one size check), when the
/// manifest determines it. Coverage cases add more.
fn minimum_check_calls(parsed: &ParsedManifest) -> Option<usize> {
    let manifest = &parsed.manifest;
    if !matches!(manifest.language.as_str(), "ts" | "js" | "python") {
        return None;
    }
    let cases = &manifest.inputs.cases;
    let generated = !parsed.active_workload
        && manifest.inputs.types.as_ref().map_or_else(
            || cases.first().is_some_and(|case| !case.args.is_empty()),
            |types| !types.is_empty(),
        );
    Some(2 * (cases.len() + if generated { 33 + 16 } else { 0 }) + 1)
}

/// A distinct, actionable outcome when a request to the ORIGINAL exceeds the
/// per-request timeout, or its worker hits the CPU-time limit. The original
/// is retained (exit 0), uncertified.
fn baseline_timeout(
    parsed: &ParsedManifest,
    mode: Mode,
    failure: &str,
    kind: u8,
) -> selection::Decision {
    use crate::manifest::{
        PRECISE_BUDGET_MS, QUICK_BUDGET_MS, REQUEST_TIMEOUT_MS_MAX, REQUEST_TIMEOUT_MS_MIN,
    };
    let manifest = &parsed.manifest;
    let failure = failure.chars().take(200).collect::<String>();
    let reduce = "Reducing the input (inputs.generated_sizes, explicit case or workload sizes) is usually the first fix";
    let mut guidance = if kind == TIMEOUT_CPU {
        let seconds = match mode {
            Mode::Quick => QUICK_BUDGET_MS,
            Mode::Precise => PRECISE_BUDGET_MS,
        } / 1000;
        format!(
            "the original's worker used up its {seconds} s CPU-time limit (the shared evaluation budget; limits.request_timeout_ms cannot raise it): {failure}. {reduce}"
        )
    } else {
        let effective = manifest.request_timeout_ms(mode);
        let source = match manifest.configured_request_timeout_ms() {
            Some(_) => "limits.request_timeout_ms",
            None if matches!(mode, Mode::Quick) => "quick-mode default",
            None => "precise-mode default",
        };
        let scope = if failure.contains("case startup") {
            "here it is startup, before any call".to_owned()
        } else if failure.starts_with("edge checks") || failure.starts_with("post-timing checks") {
            match minimum_check_calls(parsed) {
                Some(calls) => format!(
                    "here the correctness pass runs every check of the original in one request (at least {calls} calls), so each call gets roughly {} ms",
                    effective / calls as u64
                ),
                None => "here the correctness pass runs every check of the original (dozens of calls) in one request".to_owned(),
            }
        } else {
            "here one timed batch runs the calibrated calls of a sample".to_owned()
        };
        format!(
            "the original took longer than the {effective} ms per-request timeout ({source}): {failure}. \
             One request is a whole correctness pass or timed batch, not one call; {scope}. \
             {reduce}; otherwise raise limits.request_timeout_ms ({REQUEST_TIMEOUT_MS_MIN}..={REQUEST_TIMEOUT_MS_MAX})"
        )
    };
    if matches!(mode, Mode::Quick) {
        guidance.push_str(&format!(
            "; quick mode never exceeds its {QUICK_BUDGET_MS} ms budget, so use --mode precise for longer calls"
        ));
    }
    if manifest.language == "sqlite" {
        guidance.push_str(&format!(
            "; each SQLite statement also has a fixed {} ms limit",
            crate::sqlite::resources::STATEMENT_TIMEOUT_MS
        ));
    }
    selection::Decision {
        winner: "original".to_owned(),
        reason: BASELINE_TIMEOUT.to_owned(),
        guidance: Some(guidance),
    }
}

fn baseline_incomplete_reason(status: Option<&str>, budget: bool, location: &str) -> String {
    if let Some(reason) = status.filter(|reason| {
        reason.starts_with("post-timing checks") || reason.starts_with("cache confirmation:")
    }) {
        return reason.to_owned();
    }
    if budget {
        return format!("{location}: wall budget cap; insufficient complete samples");
    }
    status.unwrap_or("post-timing checks, variant original, size index n/a, case unknown: checks did not pass").to_owned()
}

fn valid_outcome_hash(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == 2 && valid_hash(&value["outcome"]) && valid_hash(&value["arguments"])
    })
}
fn valid_hash(value: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// Calls exclude input construction, hashing, and comparison (separate protocol
// phases). Allow 5 ms IPC/scheduling slack and a deliberately conservative 1000x
// ratio. This is a plausibility guard, not a high-resolution Rust timing claim.
fn check_timing_integrity(reported_us: f64, wall_us: f64) -> Result<(), String> {
    if wall_us > 5_000.0 + reported_us * 1000.0 {
        Err("timing integrity: reported duration implausibly below Rust wall time".to_owned())
    } else {
        Ok(())
    }
}

fn put(path: &Path, contents: impl AsRef<[u8]>) -> Result<(), Error> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| Error::internal("cannot create execution file", e))?;
    f.write_all(contents.as_ref())
        .map_err(|e| Error::internal("cannot write execution file", e))
}

/// Distribution-free order-statistic median interval (binomial sign interval).
/// At n=3 the range is only 75% coverage; at n>=8 it is >=95% under IID samples.
/// Runtime noise need not be IID; bounds/counts are a conservative qualification
/// heuristic, not a formal significance or adaptive-coverage guarantee.
pub(crate) fn summarize(size: u64, samples: &[f64]) -> Option<Timing> {
    if samples.len() < 3 || samples.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let median = if n.is_multiple_of(2) {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    } else {
        sorted[n / 2]
    };
    let (k, _) = selection::median_interval_parameters(n)?;
    Some(Timing {
        samples: n,
        size,
        median_us: median,
        confidence_us: ConfidenceRange {
            lower: sorted[k],
            upper: sorted[n - k - 1],
        },
    })
}

fn validate_permission_probe(detected: &Value) -> Result<(), Error> {
    if detected["permission"] != false {
        Err(unavailable(
            "Node permission probe failed; refusing unexpected filesystem access",
        ))
    } else {
        Ok(())
    }
}

/// Bounded native startup/permission/network diagnostic, using the execution profile.
pub fn doctor_node(root: &Path) -> Result<serde_json::Value, Error> {
    if !cfg!(target_os = "macos") {
        return Err(unavailable("macOS sandbox-exec is required"));
    }
    let node = find_node()?;
    let directory = RunDirectory::create(root)?;
    let policy = directory.0.join("doctor.sb");
    put(&policy, profile(&node, &[], None))?;
    let mut probe = command(&node, &policy, &directory.0);
    // Literal loopback only: no DNS and no network operation can pass Seatbelt.
    probe.args(["-e", "const net=require('node:net'); const done=(denied)=>console.log(JSON.stringify({version:process.version,release:process.release.name,source:process.release.sourceUrl,permission:process.permission.has('fs.read'),network_denied:denied})); const s=net.connect({host:'127.0.0.1',port:9}); s.on('connect',()=>{s.destroy();done(false)}); s.on('error',e=>done(['EPERM','EACCES','ERR_ACCESS_DENIED'].includes(e.code)));"]);
    let mut worker = Worker::spawn(probe).map_err(unavailable)?;
    worker
        .receive(Instant::now() + Duration::from_secs(2))
        .map_err(unavailable)
}

fn validate_code_files(
    parsed: &ParsedManifest,
    node: &Path,
    root: &Path,
    deadline: Instant,
) -> Result<(), Error> {
    if parsed.code_files.is_empty() {
        return Ok(());
    }
    let codes: Vec<_> = parsed
        .code_files
        .iter()
        .map(|record| {
            if record.variant == "original" {
                parsed.manifest.original.code.as_str()
            } else {
                parsed
                    .manifest
                    .candidates
                    .iter()
                    .find(|c| c.id == record.variant)
                    .unwrap()
                    .code
                    .as_str()
            }
        })
        .collect();
    let input = root.join("source-ranges.json");
    put(
        &input,
        serde_json::to_vec(&codes).map_err(|e| Error::internal("encode ranges", e))?,
    )?;
    let policy = root.join("source-ranges.sb");
    put(&policy, profile(node, &[&input], None))?;
    let mut c = command(node, &policy, root);
    c.arg(format!("--allow-fs-read={}", input.display())).args(["-e", r#"const fs=require('node:fs'),vm=require('node:vm'),mod=require('node:module');const codes=JSON.parse(fs.readFileSync(process.argv[1],'utf8'));let valid=true;for(const code of codes){try{const stripped=mod.stripTypeScriptTypes(code,{mode:'strip'}).trim();new vm.Script(stripped);const expr=stripped.replace(/^(?:const|let|var)\s+[A-Za-z_$][\w$]*\s*=/,'').replace(/;\s*$/,'');new vm.Script('('+expr+'\n)');}catch{valid=false;}}console.log(JSON.stringify({valid}));"#]).arg(input);
    let mut worker = Worker::spawn(c).map_err(unavailable)?;
    let response = worker.receive(deadline).map_err(unavailable)?;
    if response["valid"] == true {
        Ok(())
    } else {
        Err(Error::invalid(
            "code_file range must parse as one complete function",
        ))
    }
}

// Strip without executing source, before module admission. This preserves the
// established unsupported-TS diagnostic even when a namespace contains export.
// Trusted metadata only: resolution never loads installed package code.
pub(crate) fn package_presence(repo: &Path, names: &[String]) -> Result<Vec<String>, Error> {
    let node = find_node()?;
    let mut c = Command::new(node);
    c.env_clear().env("PATH",std::env::var_os("PATH").unwrap_or_default())
        .args(["--no-warnings","--max-old-space-size=192","-e",r#"
const path=require('node:path'),fs=require('node:fs'),{createRequire}=require('node:module');
const from=process.argv[1],names=JSON.parse(process.argv[2]),req=createRequire(path.join(from,'__package_presence.cjs'));
const missing=[];
for(const name of names){
  let found=false;
  try{req.resolve(name);found=true;}catch{}
  const parts=name.split('/'),rootName=name.startsWith('@')?parts.slice(0,2).join('/'):parts[0];
  if(!found && name===rootName){
    for(let dir=from;;dir=path.dirname(dir)){
      try{if(fs.statSync(path.join(dir,'node_modules',name,'package.json')).isFile()){found=true;break;}}catch{}
      if(path.dirname(dir)===dir)break;
    }
  }
  if(!found)missing.push('package '+name+' not found (looked in: '+from+')');
}
console.log(JSON.stringify({missing}));
"#]).arg(repo).arg(json!(names).to_string()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut worker = Worker::spawn(c).map_err(unavailable)?;
    let result = worker
        .receive(Instant::now() + Duration::from_secs(5))
        .map_err(unavailable)?;
    serde_json::from_value(result["missing"].clone())
        .map_err(|e| Error::internal("invalid package presence response", e))
}

fn strip_variant_types(
    phase: &str,
    parsed: &ParsedManifest,
    node: &Path,
    root: &Path,
    deadline: Instant,
) -> Result<Vec<String>, Error> {
    let mut codes: Vec<_> = std::iter::once(parsed.manifest.original.code.clone())
        .chain(parsed.manifest.candidates.iter().map(|c| c.code.clone()))
        .collect();
    if let Some(context) = &parsed.resolved_packages.module_context {
        for code in &mut codes {
            *code = format!(
                "{}{}{}",
                if context.strict && !context.module {
                    "\"use strict\";\n"
                } else {
                    ""
                },
                context.prelude,
                code
            );
        }
    }
    if parsed.manifest.language != "ts" {
        return Ok(codes);
    }
    strip_types(phase, codes, node, root, deadline)
}
fn strip_types(
    phase: &str,
    codes: Vec<String>,
    node: &Path,
    root: &Path,
    deadline: Instant,
) -> Result<Vec<String>, Error> {
    let input = root.join(format!("typescript-{phase}.json"));
    put(
        &input,
        serde_json::to_vec(&codes).map_err(|e| Error::internal("encode TypeScript", e))?,
    )?;
    let policy = root.join(format!("typescript-{phase}.sb"));
    put(&policy, profile(node, &[&input], None))?;
    let mut c = command(node, &policy, root);
    c.arg(format!("--allow-fs-read={}", input.display())).args(["-e", r#"const fs=require('node:fs'),strip=require('node:module').stripTypeScriptTypes;const codes=JSON.parse(fs.readFileSync(process.argv[1],'utf8'));let unsupported=false;const stripped=codes.map(code=>{try{return strip(code,{mode:'strip'});}catch(e){if(e.code==='ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX')unsupported=true;return code;}});console.log(JSON.stringify({unsupported,codes:stripped}));"#]).arg(input);
    let mut worker = Worker::spawn(c).map_err(unavailable)?;
    let result = worker.receive(deadline).map_err(unavailable)?;
    if result["unsupported"] == true {
        return Err(Error::new(
            ExitCode::Unsupported,
            "TypeScript supports erasable syntax only",
        ));
    }
    serde_json::from_value(result["codes"].clone())
        .map_err(|e| Error::internal("decode stripped TypeScript", e))
}

// Execute only package initialization in the existing isolated realm. Source
// discovery remains metadata-only; this bounded worker determines the exact
// preloaded files that need additional filesystem grants. Lazy requires consume
// the sealed source graph already in the plan, never a directory capability.
fn narrow_package_reads(
    parsed: &mut ParsedManifest,
    node: &Path,
    root: &Path,
    harness: &Path,
    deadline: Instant,
) -> Result<(), Error> {
    if parsed.manifest.packages.is_empty() {
        return Ok(());
    }
    let input = root.join("package-discovery.json");
    let source = root.join("package-discovery.js");
    put(&source, "")?;
    put(&input, serde_json::to_vec(&json!({"language":"js","entry":"null","package_discovery":true,"package_entries":parsed.resolved_packages.entries,"package_modules":parsed.resolved_packages.modules})).map_err(|e|Error::internal("encode package initialization",e))?)?;
    let policy = root.join("package-discovery.sb");
    put(&policy, profile(node, &[harness, &input, &source], None))?;
    let mut c = command(node, &policy, root);
    for file in [harness, &input, &source] {
        c.arg(format!("--allow-fs-read={}", file.display()));
    }
    c.arg(harness).arg(&input).arg(&source);
    let mut worker = Worker::spawn(c).map_err(unavailable)?;
    let result = worker.receive(deadline).map_err(unavailable)?;
    if let Some(error) = result["error"].as_str() {
        return Err(unavailable(error));
    }
    let loaded = result["loaded"]
        .as_array()
        .ok_or_else(|| unavailable("package initialization did not return its loaded modules"))?;
    let mut files = std::collections::BTreeSet::new();
    for file in loaded {
        let file = file
            .as_str()
            .ok_or_else(|| unavailable("invalid loaded package module"))?;
        let module = parsed
            .resolved_packages
            .modules
            .get(file)
            .ok_or_else(|| unavailable("unknown loaded package module"))?;
        files.insert(PathBuf::from(file));
        for path in module["metadata"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            files.insert(PathBuf::from(path));
        }
    }
    if let Some(lock) = &parsed.resolved_packages.provenance.lockfile {
        files.insert(lock.clone());
    }
    parsed.resolved_packages.provenance.read_allowlist = files.into_iter().collect();
    parsed
        .resolved_packages
        .provenance
        .excluded_read_dirs
        .clear();
    Ok(())
}

struct PreparedExecution {
    directory: RunDirectory,
    backend: Backend,
    sizes: Vec<u64>,
    version: String,
    style: Option<Result<StyleWorkspace, String>>,
    codes: Vec<Result<String, Error>>,
    admission_errors: Vec<Option<String>>,
}
enum Backend {
    JavaScript {
        node: PathBuf,
        harness: PathBuf,
        plan: PathBuf,
    },
    #[cfg(snail_python_native)]
    Python {
        plans: Vec<Option<crate::python::worker::Plan>>,
        info: Value,
    },
    /// Persistent owned workers over one immutable snapshot owned by the
    /// caller of `evaluate_cached`, never by the generic run directory.
    #[cfg(target_os = "macos")]
    Sqlite {
        descriptor: crate::sqlite::snapshot::SnapshotDescriptor,
        plans: Vec<Option<crate::sqlite::worker::SessionPlan>>,
        cpu_seconds: u64,
        info: Value,
    },
}
impl Backend {
    fn node(&self) -> Option<&Path> {
        match self {
            Self::JavaScript { node, .. } => Some(node),
            #[cfg(snail_python_native)]
            Self::Python { .. } => None,
            #[cfg(target_os = "macos")]
            Self::Sqlite { .. } => None,
        }
    }
    /// Native workers report their own body clock; selection also requires
    /// independent parent-wall evidence and fresh paired samples.
    fn native(&self) -> bool {
        match self {
            Self::JavaScript { .. } => false,
            #[cfg(snail_python_native)]
            Self::Python { .. } => true,
            #[cfg(target_os = "macos")]
            Self::Sqlite { .. } => true,
        }
    }
    fn sqlite(&self) -> bool {
        #[cfg(target_os = "macos")]
        return matches!(self, Self::Sqlite { .. });
        #[cfg(not(target_os = "macos"))]
        false
    }
    /// Spawn a worker; SQLite receives its launch record only now, when the
    /// actual child PID is known, before the parent waits for readiness.
    fn spawn(&self, index: usize, command: Command) -> Result<Worker, String> {
        let worker = Worker::spawn(command)?;
        #[cfg(target_os = "macos")]
        if let Self::Sqlite {
            descriptor,
            plans,
            cpu_seconds,
            ..
        } = self
        {
            let mut worker = worker;
            let plan = plans
                .get(index)
                .and_then(Option::as_ref)
                .ok_or("missing admitted SQLite statement")?;
            let bytes = crate::sqlite::worker::session_bootstrap(
                worker.child.id(),
                descriptor,
                *cpu_seconds,
                plan,
            )
            .map_err(|error| error.to_string())?;
            worker
                .input
                .write_all(&bytes)
                .and_then(|_| worker.input.flush())
                .map_err(|error| format!("cannot start SQLite worker: {error}"))?;
            return Ok(worker);
        }
        let _ = index;
        Ok(worker)
    }
    fn heap_limit(&self) -> Option<u64> {
        self.node().map(|_| 192)
    }
    fn second_seed(&self) -> Option<u32> {
        match self {
            Self::JavaScript { .. } => None,
            #[cfg(snail_python_native)]
            Self::Python { .. } => Some(1),
            #[cfg(target_os = "macos")]
            Self::Sqlite { .. } => None,
        }
    }
    fn sandbox(&self) -> &'static str {
        match self {
            Self::JavaScript { .. } => {
                "macOS Seatbelt deny-default/deny-network + Node --permission"
            }
            #[cfg(snail_python_native)]
            Self::Python { .. } => {
                "macOS Seatbelt deny-default/deny-network + native CPython adapter"
            }
            #[cfg(target_os = "macos")]
            Self::Sqlite { .. } => {
                "macOS Seatbelt deny-default/deny-network + owned read-only SQLite worker"
            }
        }
    }
    fn startup_error(&self, ready: &Value) -> Error {
        let code = if ready["unavailable"] == true {
            ExitCode::RuntimeUnavailable
        } else if ready["invalid"] == true {
            ExitCode::InvalidManifest
        } else {
            ExitCode::Unsupported
        };
        let reason = ready["error"]
            .as_str()
            .unwrap_or("worker initialization failed");
        let message = if self.node().is_some() {
            format!("TypeScript syntax not supported (erasable syntax only): {reason}")
        } else {
            reason.to_owned()
        };
        Error::new(code, message)
    }
    fn record_runtime(&self, report: &mut Report<'_>, version: String) {
        match self {
            Self::JavaScript { .. } => report.runtime_versions.detected_node = Some(version),
            #[cfg(snail_python_native)]
            Self::Python { info, .. } => {
                report.python = Some(info.clone());
                report.runtime_versions.status = "selected CPython identity verified";
            }
            #[cfg(target_os = "macos")]
            Self::Sqlite { info, .. } => {
                report.sqlite = Some(info.clone());
                report.runtime_versions.status = "pinned bundled SQLite identity verified";
            }
        }
    }
    fn command(
        &self,
        index: usize,
        code: &str,
        root: &Path,
        parsed: &ParsedManifest,
    ) -> Result<Command, Error> {
        self.command_seed(index, code, root, parsed, 0)
    }
    fn command_seed(
        &self,
        index: usize,
        code: &str,
        root: &Path,
        parsed: &ParsedManifest,
        seed: u32,
    ) -> Result<Command, Error> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Sqlite { .. } => {
                if seed != 0 {
                    return Err(Error::invalid("unexpected SQLite hash seed"));
                }
                let executable = std::env::current_exe()
                    .map_err(|e| Error::internal("resolve SQLite worker", e))?;
                let mut c = Command::new(executable);
                c.arg("--_sqlite-worker")
                    .current_dir(root)
                    .env_clear()
                    .env("TZ", "UTC")
                    .env("HOME", root)
                    .env("TMPDIR", root)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                use std::os::unix::process::CommandExt;
                c.process_group(0);
                let _ = (index, code, parsed);
                Ok(c)
            }
            #[cfg(snail_python_native)]
            Self::Python { plans, .. } => {
                let mut plan = plans
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Error::invalid("missing admitted Python declaration"))?
                    .clone();
                plan.inventory.validate_metadata(&plan.metadata)?;
                plan.hash_seed = seed;
                let file = root.join(format!("variant-{index}-seed-{seed}.json"));
                let data = serde_json::to_vec(&plan)
                    .map_err(|e| Error::internal("encode Python plan", e))?;
                if data.len() > MAX_RESPONSE {
                    return Err(Error::new(
                        ExitCode::Unsupported,
                        "Python worker plan exceeded 8 MiB",
                    ));
                }
                put(&file, data)?;
                let executable = std::env::current_exe()
                    .map_err(|e| Error::internal("resolve native worker", e))?;
                let mut c = Command::new(executable);
                c.arg("__snail-python-worker")
                    .arg(file)
                    .current_dir(root)
                    .env_clear()
                    .env("TZ", "UTC")
                    .env("LANG", "en_US.UTF-8")
                    .env("HOME", root)
                    .env("TMPDIR", root)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    c.process_group(0);
                }
                Ok(c)
            }
            Self::JavaScript {
                node,
                harness,
                plan,
            } => {
                if seed != 0 {
                    return Err(Error::invalid("unexpected JavaScript hash seed"));
                }
                let file = root.join(format!("variant-{index}.{}", parsed.manifest.language));
                let policy = root.join(format!("variant-{index}.sb"));
                put(&file, code)?;
                let mut policy_text = profile(node, &[harness, plan, &file], None);
                for path in &parsed.resolved_packages.provenance.read_allowlist {
                    policy_text.push_str(&format!(
                        "(allow file-read* (literal {}))\n",
                        json!(path.to_string_lossy())
                    ));
                }
                put(&policy, policy_text)?;
                let mut c = command(node, &policy, root);
                for path in [harness, plan, &file] {
                    c.arg(format!("--allow-fs-read={}", path.display()));
                }
                for path in &parsed.resolved_packages.provenance.read_allowlist {
                    c.arg(format!("--allow-fs-read={}", path.display()));
                }
                c.arg(harness).arg(plan).arg(&file);
                Ok(c)
            }
        }
    }
}
fn prepare_javascript(
    parsed: &mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    links: &crate::readonly_links::Links,
    deadline: Instant,
) -> Result<Option<PreparedExecution>, Error> {
    let node = find_node()?;
    if !cfg!(target_os = "macos") || !Path::new("/usr/bin/sandbox-exec").is_file() {
        return Err(unavailable(
            "macOS sandbox-exec is required; refusing to run unsandboxed",
        ));
    }
    let manifest = &parsed.manifest;
    if manifest.candidates.len() > 16
        || manifest.inputs.cases.len() > 256
        || manifest.original.code.len() > 256 * 1024
        || manifest
            .candidates
            .iter()
            .any(|c| c.code.len() > 256 * 1024)
        || manifest
            .inputs
            .generated_sizes
            .as_ref()
            .is_some_and(|s| s.iter().any(|n| *n > 1_000_000))
    {
        return Err(Error::new(
            ExitCode::Unsupported,
            "execution limits: 16 candidates, 256 cases, 256 KiB code per variant, generated sizes <=1000000",
        ));
    }
    let directory = RunDirectory::create(workspace.root())?;
    let root = &directory.0;
    parsed.resolved_packages.module_context = crate::relative_imports::Context::discover(parsed)?;
    if let Some(context) = &mut parsed.resolved_packages.module_context {
        let codes = context.modules.values().map(|m| m.source.clone()).collect();
        let stripped = strip_types("modules", codes, &node, root, deadline)?;
        for (module, source) in context.modules.values_mut().zip(stripped) {
            module.source = source;
        }
        context.validate()?;
    }
    let stripped = strip_variant_types("admission", parsed, &node, root, deadline)?;
    let allowed: Vec<_> = parsed
        .manifest
        .packages
        .iter()
        .cloned()
        .chain(parsed.manifest.imports.keys().cloned())
        .chain(
            parsed
                .resolved_packages
                .module_context
                .iter()
                .flat_map(|c| c.imports.values().flat_map(|m| m.keys().cloned())),
        )
        .collect();
    let native = parsed
        .resolved_packages
        .module_context
        .as_ref()
        .is_some_and(|c| c.module);
    let root_targets = parsed
        .resolved_packages
        .module_context
        .as_ref()
        .and_then(|c| c.imports.get(&c.root))
        .cloned()
        .unwrap_or_default();
    let prepare = |code: &str, allowed: &[String]| {
        if native {
            crate::packages::prepare_module_code(code, allowed, &root_targets)
        } else {
            crate::packages::prepare_code(code, allowed)
        }
    };
    prepare(&stripped[0], &allowed)?;
    if let Some(context) = &mut parsed.resolved_packages.module_context {
        for (id, module) in &mut context.modules {
            let uses = crate::source_lex::identifier_uses(
                &module.source,
                &["require", "globalThis", "process"],
            )
            .ok_or_else(|| {
                Error::new(ExitCode::Unsupported, "ambiguous relative module context")
            })?;
            if uses.iter().any(|used| *used) {
                return Err(Error::new(
                    ExitCode::Unsupported,
                    "pure relative modules use static imports, not ambient loaders or globals",
                ));
            }
            module.source = crate::packages::prepare_module_code(
                &module.source,
                &allowed,
                &context.imports[id],
            )?;
        }
    }
    let original_fragment = parsed
        .code_files
        .iter()
        .find(|r| r.variant == "original")
        .and_then(|r| r.fragment.as_ref());
    let admission_errors: Vec<_> = stripped
        .iter()
        .skip(1)
        .enumerate()
        .map(|(index, code)| {
            original_fragment
                .and_then(|f| f.replacement(&parsed.manifest.candidates[index].code).err())
                .or_else(|| prepare(code, &allowed).err())
                .map(|e| e.to_string())
        })
        .collect();
    if !parsed.manifest.packages.is_empty() {
        let repo = parsed
            .code_files
            .iter()
            .find(|r| r.variant == "original")
            .and_then(|r| r.path.parent())
            .map(Path::to_owned)
            .or_else(|| parsed.manifest.repo.clone())
            .unwrap_or(
                std::env::current_dir()
                    .map_err(|e| Error::internal("cannot resolve target repo", e))?,
            );
        let mut c = Command::new(&node);
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .args([
                "--no-warnings",
                "--max-old-space-size=192",
                "-e",
                crate::packages::RESOLVER,
            ])
            .arg(repo)
            .arg(json!(parsed.manifest.packages).to_string())
            .arg(
                serde_json::to_string(
                    &parsed
                        .resolved_packages
                        .module_context
                        .as_ref()
                        .map(|c| c.package_requests.values().collect::<Vec<_>>())
                        .unwrap_or_default(),
                )
                .map_err(|e| Error::internal("encode scoped packages", e))?,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let mut resolver = Worker::spawn(c).map_err(unavailable)?;
        let result = resolver.receive(deadline).map_err(unavailable)?;
        if let Some(reason) = result["error"].as_str() {
            return Err(unavailable(reason));
        }
        let module_context = parsed.resolved_packages.module_context.take();
        parsed.resolved_packages = serde_json::from_value(result)
            .map_err(|e| Error::internal("invalid package resolution", e))?;
        parsed.resolved_packages.module_context = module_context;
        parsed.resolved_packages.hash_graph();
        if parsed
            .resolved_packages
            .provenance
            .read_allowlist
            .iter()
            .any(|path| {
                path.starts_with(workspace.root())
                    || (path.is_dir() && workspace.root().starts_with(path))
            })
        {
            return Err(Error::new(
                ExitCode::Usage,
                "--workdir must not overlap resolved package read allowlist",
            ));
        }
    }
    if parsed.resolved_packages.module_context.is_some() {
        parsed.resolved_packages.hash_graph();
    }
    let harness = root.join("harness.cjs");
    let plan = root.join("plan.json");
    let sizes = parsed
        .manifest
        .inputs
        .generated_sizes
        .clone()
        .unwrap_or_else(|| vec![10, 1000, 100000]);
    put(&harness, HARNESS)?;
    narrow_package_reads(parsed, &node, root, &harness, deadline)?;
    put(
        &plan,
        serde_json::to_vec(&json!({
            "language": parsed.manifest.language, "entry": parsed.manifest.original.entry,
            "inputs": parsed.manifest.inputs, "mocks": parsed.manifest.mocks,
            "sizes": sizes, "seed": parsed.generation_seed,
            "workload": parsed.active_workload,
            "imports": parsed.manifest.imports, "patterns": crate::string_pattern::plans(&parsed.manifest.inputs.types),
            "package_entries": parsed.resolved_packages.entries, "package_modules": parsed.resolved_packages.modules,
            "module_context": parsed.resolved_packages.module_context,
        }))
        .map_err(|e| Error::internal("cannot encode plan", e))?,
    )?;
    let probe_profile = root.join("probe.sb");
    put(&probe_profile, profile(&node, &[], None))?;
    let mut probe = command(&node, &probe_profile, root);
    probe.args(["-e", "console.log(JSON.stringify({version:process.version,permission:process.permission.has('fs.read')}))"]);
    let mut probe = Worker::spawn(probe).map_err(unavailable)?;
    let detected = match probe.receive(deadline) {
        Err(_) if matches!(mode, Mode::Quick) && Instant::now() >= deadline => {
            return Ok(None);
        }
        result => {
            result.map_err(|e| unavailable(format!("Node/sandbox startup probe failed: {e}")))?
        }
    };
    validate_permission_probe(&detected)?;
    let version = detected["version"]
        .as_str()
        .ok_or_else(|| unavailable("cannot detect Node version"))?
        .to_owned();
    if version
        .trim_start_matches('v')
        .split('.')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
        < 24
    {
        return Err(unavailable(
            "Node v24+ with permissions and type stripping is required",
        ));
    }
    drop(probe);
    validate_code_files(parsed, &node, root, deadline)?;
    let mut style = parsed.manifest.repo.as_ref().map(|repo| {
        StyleWorkspace::prepare(
            repo,
            root,
            &parsed.manifest.original.code,
            &parsed.manifest.language,
            links,
            parsed
                .code_files
                .iter()
                .find(|r| r.variant == "original")
                .and_then(|r| r.fragment.clone()),
            deadline,
        )
    });
    format_candidates(parsed, &mut style, &node, deadline);
    let stripped = strip_variant_types("formatted", parsed, &node, root, deadline)?;
    // Formatting is trusted but admission is repeated on the measured bytes.
    let codes = stripped
        .iter()
        .map(|code| prepare(code, &allowed))
        .collect::<Vec<_>>();
    Ok(Some(PreparedExecution {
        directory,
        backend: Backend::JavaScript {
            node,
            harness,
            plan,
        },
        sizes,
        version,
        style,
        codes,
        admission_errors,
    }))
}

#[cfg(not(snail_python_native))]
fn prepare_python(
    _parsed: &mut ParsedManifest,
    _mode: Mode,
    _workspace: &Workspace,
    _deadline: Instant,
) -> Result<Option<PreparedExecution>, Error> {
    Err(unavailable("this build has no native Python adapter"))
}
#[cfg(snail_python_native)]
fn prepare_python(
    parsed: &mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    deadline: Instant,
) -> Result<Option<PreparedExecution>, Error> {
    use crate::python::{Metadata, isolation::Inventory, native, worker::Plan};
    let manifest = &parsed.manifest;
    let options = manifest
        .python
        .as_ref()
        .ok_or_else(|| Error::invalid("language:python requires python.interpreter"))?;
    if manifest.candidates.len() > 16
        || manifest.inputs.cases.len() > 256
        || manifest.original.code.len() > 256 * 1024
        || manifest
            .candidates
            .iter()
            .any(|c| c.code.len() > 256 * 1024)
        || manifest
            .inputs
            .generated_sizes
            .as_ref()
            .is_some_and(|s| s.iter().any(|n| *n > 1_000_000))
    {
        return Err(Error::new(
            ExitCode::Unsupported,
            "execution limits: 16 candidates, 256 cases, 256 KiB code per variant, generated sizes <=1000000",
        ));
    }
    let metadata = Metadata::discover(&options.interpreter, workspace.root())?;
    let directory = RunDirectory::create(workspace.root())?;
    let root = &directory.0;
    let adapter = native::extract(root)?;
    let adapter = std::fs::canonicalize(&adapter)
        .map_err(|error| Error::internal("resolve Python adapter", error))?;
    let _loaded = native::Loaded::open(&metadata, &adapter)?;
    let mut inventory = Inventory::runtime(&metadata)?;
    inventory.add_file(&adapter)?;
    crate::python::input_policy::Policy::new(
        manifest.inputs.types.clone().unwrap_or_default(),
        parsed.generation_seed,
    )?;
    let sizes = manifest
        .inputs
        .generated_sizes
        .clone()
        .unwrap_or_else(|| vec![10, 1000, 100000]);
    let mut graph =
        crate::python::dependencies::Graph::new(&metadata, &manifest.packages, deadline)?;
    let package_roots = graph.roots();
    let mut plans = Vec::new();
    let mut codes = Vec::new();
    let mut admission_errors = Vec::new();
    for (index, source) in std::iter::once(&manifest.original.code)
        .chain(manifest.candidates.iter().map(|candidate| &candidate.code))
        .enumerate()
    {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let declaration = metadata
            .analyze(source, manifest.original.entry.as_deref(), &package_roots)
            .and_then(|declaration| {
                let admitted = graph.admit(&declaration.imports)?;
                Ok((declaration, admitted))
            });
        match declaration {
            Ok((declaration, admitted)) => {
                let dependencies = admitted.prepare(&[]);
                let preloads = dependencies.public.clone();
                codes.push(Ok(declaration.code.clone()));
                plans.push(Some(Plan {
                    metadata: metadata.clone(),
                    inventory: inventory.clone(),
                    adapter: adapter.clone(),
                    declaration,
                    preloads,
                    dependencies,
                    inputs: manifest.inputs.clone(),
                    sizes: sizes.iter().map(|size| *size as u32).collect(),
                    generation_seed: parsed.generation_seed,
                    hash_seed: 0,
                    workload: parsed.active_workload,
                    cpu_seconds: if matches!(mode, Mode::Quick) { 8 } else { 60 },
                }));
                if index > 0 {
                    admission_errors.push(None);
                }
            }
            Err(error) => {
                if index == 0 {
                    return Err(error);
                }
                admission_errors.push(Some(error.to_string()));
                codes.push(Err(error));
                plans.push(None);
            }
        }
    }
    let runtime_files: std::collections::BTreeMap<_, _> = inventory
        .files
        .iter()
        .filter(|(path, _)| **path != adapter)
        .map(|(path, hash)| (path.clone(), hash.clone()))
        .collect();
    let (paths, graph_info) = graph.snapshot(root, &mut inventory)?;
    for plan in plans.iter_mut().flatten() {
        plan.inventory = inventory.clone();
        plan.dependencies.paths = paths.clone();
    }
    let info = json!({"runtime":metadata,"adapter_build":native::build_identity(),"runtime_files":runtime_files,"distributions":graph_info["distributions"],"source_files":graph_info["source_files"],"correctness_hash_seeds":[0,1],"timing_hash_seed":0,"gc_policy":"normal enabled; private full collection at check-phase boundaries","hard_rss_limit":null});
    let version = format!(
        "{:x}",
        sha2::Sha256::digest(
            crate::json_input::canonical(&info, true).expect("serializable Python identity")
        )
    );
    Ok(Some(PreparedExecution {
        directory,
        backend: Backend::Python { plans, info },
        sizes,
        version,
        style: None,
        codes,
        admission_errors,
    }))
}

pub fn evaluate<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
) -> Result<Report<'a>, Error> {
    evaluate_cached(parsed, mode, workspace, None)
}
pub fn evaluate_cached<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    context: Option<&crate::cache::Context<'_>>,
) -> Result<Report<'a>, Error> {
    if parsed.manifest.language == "sqlite" {
        return evaluate_sqlite(parsed, mode, workspace, context);
    }
    evaluate_with(parsed, mode, workspace, context, None)
}

/// The SQLite owned workers enforce their boundary with Seatbelt. Other
/// platforms fail closed before the template is read or copied.
#[cfg(not(target_os = "macos"))]
struct SqliteRun<'s>(std::convert::Infallible, std::marker::PhantomData<&'s ()>);
#[cfg(not(target_os = "macos"))]
fn evaluate_sqlite<'a>(
    _parsed: &'a mut ParsedManifest,
    _mode: Mode,
    _workspace: &Workspace,
    _context: Option<&crate::cache::Context<'_>>,
) -> Result<Report<'a>, Error> {
    Err(unavailable(
        "SQLite execution requires macOS: its owned worker boundary uses Seatbelt, and other platforms fail closed",
    ))
}

#[cfg(target_os = "macos")]
struct SqliteRun<'s> {
    snapshot: &'s crate::sqlite::snapshot::OwnedSnapshot,
    template_digest: [u8; 32],
}

/// The caller, not the generic run directory, owns the snapshot: cleanup is
/// explicit, retains unexpected entries and turns any failure into an error.
#[cfg(target_os = "macos")]
fn evaluate_sqlite<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    context: Option<&crate::cache::Context<'_>>,
) -> Result<Report<'a>, Error> {
    use crate::sqlite::{snapshot::OwnedSnapshot, source::SourceIdentity};
    let template = parsed
        .manifest
        .sqlite
        .as_ref()
        .ok_or_else(|| Error::invalid("SQLite requires sqlite.template"))?
        .template
        .clone();
    let source = SourceIdentity::capture(&template)
        .map_err(|reason| Error::invalid(format!("SQLite template: {reason}")))?;
    let mut reserved = vec![template];
    reserved.extend(parsed.code_files.iter().map(|record| record.path.clone()));
    let snapshot =
        OwnedSnapshot::create(&source, workspace.root(), &reserved).map_err(|reason| {
            Error::new(ExitCode::Unsupported, format!("SQLite snapshot: {reason}"))
        })?;
    parsed.sqlite_template_digest = Some(source.digest());
    let run = SqliteRun {
        snapshot: &snapshot,
        template_digest: source.digest(),
    };
    let result = evaluate_with(parsed, mode, workspace, context, Some(run));
    let unchanged = source.validate();
    let cleanup = snapshot.cleanup();
    let mut report = result?;
    cleanup.map_err(|reason| {
        Error::new(
            ExitCode::Internal,
            format!("SQLite snapshot cleanup failed: {reason}"),
        )
    })?;
    unchanged.map_err(|reason| {
        Error::invalid(format!("SQLite template changed during the run: {reason}"))
    })?;
    if let Some(info) = report.sqlite.as_mut() {
        info["snapshot_cleanup"] = json!("removed");
    }
    Ok(report)
}

#[cfg(target_os = "macos")]
fn prepare_sqlite(
    parsed: &mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    run: SqliteRun<'_>,
) -> Result<Option<PreparedExecution>, Error> {
    use crate::sqlite::worker::SessionPlan;
    let manifest = &parsed.manifest;
    let options = manifest
        .sqlite
        .as_ref()
        .ok_or_else(|| Error::invalid("SQLite requires sqlite.template"))?;
    if manifest.candidates.len() > 16 {
        return Err(Error::new(
            ExitCode::Unsupported,
            "execution limits: 16 candidates",
        ));
    }
    let runtime = crate::sqlite::runtime::identity().map_err(unavailable)?;
    let descriptor = run
        .snapshot
        .worker_descriptor()
        .map_err(|reason| Error::new(ExitCode::Unsupported, reason))?;
    let directory = RunDirectory::create(workspace.root())?;
    let cases: Vec<Vec<Value>> = manifest
        .inputs
        .cases
        .iter()
        .map(|case| case.args.clone())
        .collect();
    let mut plans = Vec::new();
    let mut codes = Vec::new();
    let mut admission_errors = Vec::new();
    for (index, code) in std::iter::once(&manifest.original.code)
        .chain(manifest.candidates.iter().map(|candidate| &candidate.code))
        .enumerate()
    {
        // Statement admission needs the verified catalog, so it happens in
        // each owned worker; a refused candidate fails alone at startup.
        plans.push(Some(SessionPlan {
            original_sql: manifest.original.code.clone(),
            sql: code.clone(),
            parameters: options.parameters.clone(),
            cases: cases.clone(),
            generation_seed: parsed.generation_seed,
            workload: parsed.active_workload,
            size: SQLITE_BATCH_SIZE,
        }));
        codes.push(Ok(code.clone()));
        if index > 0 {
            admission_errors.push(None);
        }
    }
    let digest: String = run
        .template_digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let info = json!({
        "library_version": runtime.version,
        "compile_options": runtime.compile_options,
        "template_sha256": digest,
        "parameters": options.parameters,
        "verdict_scope": "fixed template: one data size; parameter sets vary, table sizes do not",
        "timing": "bind, step, full row materialization, reset and clear; native monotonic clock plus independent parent wall",
        "snapshot": "private read-only copy beneath the workdir, shared by all variant workers (one OS page cache)",
    });
    let version = format!(
        "{:x}",
        sha2::Sha256::digest(
            crate::json_input::canonical(&info, true).expect("serializable SQLite identity")
        )
    );
    Ok(Some(PreparedExecution {
        directory,
        backend: Backend::Sqlite {
            descriptor,
            plans,
            cpu_seconds: if matches!(mode, Mode::Quick) { 8 } else { 60 },
            info,
        },
        sizes: vec![u64::from(SQLITE_BATCH_SIZE)],
        version,
        style: None,
        codes,
        admission_errors,
    }))
}
/// SQLite parameters are scalars; this bounds generated TEXT/BLOB lengths.
#[cfg(target_os = "macos")]
const SQLITE_BATCH_SIZE: u32 = 16;

// Must-differ compares returned values only. Ordinary checks still compare
// errors, mocks, argument mutations, and return-to-input aliasing separately.
fn must_differ_failure(results: &[Value], pairs: &[[usize; 2]]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let checks: HashMap<&str, &Value> = results
        .iter()
        .filter_map(|v| Some((v["name"].as_str()?, v)))
        .collect();
    for zone in ["UTC", "America/New_York"] {
        for &[left, right] in pairs {
            let [a, b] = [left, right].map(|i| format!("{zone}:explicit:{i}"));
            let result_hash = |name: &str| checks.get(name).and_then(|v| v["result_hash"].as_str());
            match (result_hash(&a), result_hash(&b)) {
                (Some(a), Some(b)) if a != b => (),
                (Some(_), Some(_)) => {
                    return Some(format!("must_differ: {a} and {b} returned equal values"));
                }
                _ => {
                    return Some(format!(
                        "must_differ: {a} and {b} must both return or resolve successfully"
                    ));
                }
            }
        }
    }
    None
}

fn first_non_repeatable_check<'a>(first: &'a [Value], repeated: &'a [Value]) -> Option<&'a str> {
    let first_difference = first
        .iter()
        .zip(repeated)
        .find(|(a, b)| a["name"] != b["name"] || a["kind"] != b["kind"] || a["hash"] != b["hash"]);
    let changed = first_difference.map(|(a, _)| a).or_else(|| {
        first
            .get(repeated.len())
            .or_else(|| repeated.get(first.len()))
    })?;
    Some(changed["name"].as_str().unwrap_or("unknown case"))
}

/// Recognize exact source and a deliberately narrow comment-only edit. Use
/// parser spans, never a textual search over literals/regexes, and do not
/// erase line breaks or separators that could change JavaScript syntax.
fn comparable_source<'a>(code: &'a str, language: &str) -> std::borrow::Cow<'a, str> {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;
    use std::borrow::Cow;

    if !matches!(language, "js" | "ts") || !code.contains("/*") {
        return Cow::Borrowed(code);
    }
    let allocator = Allocator::default();
    let source_type = if language == "ts" {
        SourceType::ts()
    } else {
        SourceType::unambiguous()
    };
    let parsed = Parser::new(&allocator, code, source_type).parse();
    if !parsed.errors.is_empty() {
        return Cow::Borrowed(code);
    }
    let mut stripped = String::new();
    let mut cursor = 0;
    for comment in &parsed.program.comments {
        let start = comment.span.start as usize;
        let end = comment.span.end as usize;
        if start > cursor
            && end < code.len()
            && matches!(code.as_bytes()[start - 1], b' ' | b'\t')
            && matches!(code.as_bytes()[end], b' ' | b'\t')
            && code[start..end].starts_with("/*")
            && !code[start..end].contains(['\n', '\r', '\u{2028}', '\u{2029}'])
        {
            stripped.push_str(&code[cursor..start]);
            cursor = end + 1;
        }
    }
    if cursor == 0 {
        return Cow::Borrowed(code);
    }
    stripped.push_str(&code[cursor..]);
    Cow::Owned(stripped)
}

/// Stage wall estimates for one size from the final checked calibration.
/// A variant can have a valid observation at one size and fail a later size.
struct RoundProjection {
    oracle: Duration,
    calls: usize,
    variant_wall_us: Vec<Option<f64>>,
}

fn project_round(points: &[RoundProjection], next_calls: &[usize], sampled: &[bool]) -> Duration {
    points
        .iter()
        .zip(next_calls)
        .map(|(point, &calls)| {
            let variants_us: f64 = point
                .variant_wall_us
                .iter()
                .zip(sampled)
                .filter_map(|(wall_per_call, sampled)| if *sampled { *wall_per_call } else { None })
                .sum();
            point.oracle.mul_f64(calls as f64 / point.calls as f64)
                + Duration::from_secs_f64(variants_us * calls as f64 / 1e6)
        })
        .sum()
}

fn evaluate_with<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    workspace: &Workspace,
    context: Option<&crate::cache::Context<'_>>,
    sqlite: Option<SqliteRun<'_>>,
) -> Result<Report<'a>, Error> {
    let start = context.map_or_else(Instant::now, |c| c.start);
    let deadline = context.map_or_else(
        || start + Duration::from_secs(if matches!(mode, Mode::Quick) { 8 } else { 60 }),
        |c| c.deadline(mode),
    );
    let sources = parsed
        .code_files
        .iter()
        .map(|r| r.path.clone())
        .collect::<Vec<_>>();
    let links = if let Some(repo) = &parsed.manifest.repo {
        crate::readonly_links::Links::new(repo, &parsed.manifest.link_readonly, &sources)?
    } else {
        if !parsed.manifest.link_readonly.is_empty() {
            return Err(Error::invalid("link_readonly requires repo or --repo"));
        }
        crate::readonly_links::Links::default()
    };
    let Some(PreparedExecution {
        directory,
        backend,
        sizes,
        version,
        mut style,
        codes,
        admission_errors,
    }) = (if let Some(run) = sqlite {
        #[cfg(target_os = "macos")]
        {
            prepare_sqlite(parsed, mode, workspace, run)?
        }
        #[cfg(not(target_os = "macos"))]
        match run.0 {}
    } else if parsed.manifest.language == "python" {
        prepare_python(parsed, mode, workspace, deadline)?
    } else {
        prepare_javascript(parsed, mode, workspace, &links, deadline)?
    })
    else {
        return Ok(Report::budget_reached(parsed, mode, "startup incomplete"));
    };
    let root = &directory.0;
    // Applies symmetrically to the original and every candidate.
    let request_cap = Duration::from_millis(parsed.manifest.request_timeout_ms(mode));
    let manifest = &parsed.manifest;
    let mut report = Report::step1(parsed, mode);
    report.execution = Some(ExecutionDetails {
        sandbox: backend.sandbox(),
        heap_limit_mib: backend.heap_limit(),
        request_timeout_ms: request_cap.as_millis() as u64,
        budget_ms: deadline.duration_since(start).as_millis() as u64,
        total_wall_ms: 0.0,
        startup_ms: start.elapsed().as_secs_f64() * 1000.0,
        validation_ms: 0.0,
        timezones: ["UTC", "America/New_York"],
        seed: parsed.generation_seed,
        iterations_per_sample: 8,
        calibrated_iterations_per_size: vec![8; 3],
        target_sample_us: target_work_us(mode) as u64,
        input_types: json!(parsed.manifest.inputs.types),
        scaling: json!({"status":"unknown","path":null}),
    });
    let cache = crate::cache::Session::new(context, parsed, &version, None, mode);
    report.runtime_versions.status = "detected; requested versions are advisory, not constraints";
    backend.record_runtime(&mut report, version);
    report.decision = selection::Decision::original("no_qualifying_candidate");
    let mut workers: Vec<Option<Worker>> = Vec::new();
    let original_unresolved = Arc::new(AtomicBool::new(false));
    let original_timed_out = Arc::new(AtomicU8::new(TIMEOUT_NONE));
    let mut reference_worker = None;
    let mut runtime_identity = Value::Null;
    let mut diagnostics = Vec::new();
    let mut checks: Vec<Option<Vec<Value>>> = Vec::new();
    let mut primary_check_costs = vec![Duration::ZERO; codes.len()];
    let must_differ = manifest.inputs.must_differ.as_deref().unwrap_or_default();
    let mut checks_exhausted_budget = false;
    let mut interpreter_startup_exhausted = false;
    for (index, code) in codes.iter().enumerate() {
        let error = if index > 0 {
            admission_errors[index - 1].clone()
        } else {
            None
        }
        .or_else(|| code.as_ref().err().map(|e| e.to_string()));
        if let Some(error) = error {
            if index == 0 {
                return Err(Error::new(ExitCode::Unsupported, error));
            }
            let candidate = &mut report.candidates[index - 1];
            candidate.status = "failed";
            candidate.reason = Some(error);
            workers.push(None);
            checks.push(None);
            continue;
        }
        let code = code.as_ref().expect("admitted above");
        if index > 0
            && let Some(format) = parsed.formatting.iter().find(|f| {
                f.candidate == manifest.candidates[index - 1].id && f.status != "formatted"
            })
        {
            let candidate = &mut report.candidates[index - 1];
            candidate.status = "failed";
            candidate.reason = format.reason.clone();
            candidate.style_checks.push(StyleCheck {
                tool: "prettier".into(),
                status: format
                    .reason
                    .clone()
                    .unwrap_or_else(|| "failed: formatting refused".into()),
            });
            workers.push(None);
            checks.push(None);
            continue;
        }
        let worker_start = Instant::now();
        let c = backend.command(index, code, root, parsed)?;
        let mut startup_elapsed = None;
        let mut checks_started = false;
        let mut non_repeatable_case = None;
        let evaluated = (|| {
            if Instant::now() >= deadline {
                return Err(ExecutionFailure::Budget(
                    "evaluation budget reached before correctness checks".into(),
                ));
            }
            let startup_reason = |reason| {
                format!(
                    "edge checks, variant {}, size index n/a, case startup: {reason}",
                    variant_name(parsed, index)
                )
            };
            let mut worker = backend.spawn(index, c).map_err(startup_reason)?;
            if index == 0 {
                worker.unresolved_name = Arc::clone(&original_unresolved);
                worker.timeout_kind = Arc::clone(&original_timed_out);
            }
            worker.request_cap = request_cap;
            let ready = worker
                .receive_typed(deadline)
                .map_err(|failure| failure.with_context(startup_reason))?;
            if ready["unsupported"] == true
                || ready["unavailable"] == true
                || ready["invalid"] == true
            {
                return Ok((None, None, Some(backend.startup_error(&ready))));
            }
            if ready["ready"] != true {
                return Err(ready["error"].as_str().unwrap_or("worker not ready").into());
            }
            if backend.sqlite() {
                // Library, limits, layout and comparison policy must be the
                // same for every variant over the same snapshot.
                let settings = report
                    .sqlite
                    .as_mut()
                    .ok_or("missing SQLite runtime identity")?;
                if index == 0 {
                    settings["connection"] = ready["sqlite"].clone();
                } else if settings["connection"] != ready["sqlite"] {
                    return Err("SQLite connection settings differ across variants".into());
                }
            }
            #[cfg(snail_python_native)]
            if backend.second_seed().is_some() {
                let settings: crate::python::RuntimeSettings =
                    serde_json::from_value(ready["interpreter_settings"].clone())
                        .map_err(|error| format!("invalid Python interpreter settings: {error}"))?;
                settings.validate().map_err(|error| error.to_string())?;
                if index == 0 {
                    report
                        .python
                        .as_mut()
                        .ok_or("missing Python runtime identity")?["interpreter_settings"] =
                        ready["interpreter_settings"].clone();
                } else if report
                    .python
                    .as_ref()
                    .ok_or("missing Python runtime identity")?["interpreter_settings"]
                    != ready["interpreter_settings"]
                {
                    return Err("Python interpreter settings differ across variants".into());
                }
            }
            startup_elapsed = Some(worker_start.elapsed());
            if Instant::now() >= deadline {
                return Err(ExecutionFailure::Budget(
                    "evaluation budget reached before correctness checks".into(),
                ));
            }
            if index == 0 {
                runtime_identity = ready.clone();
            }
            worker.trace = crate::timing_trace::actor("primary", None, index);
            checks_started = true;
            let validation_start = Instant::now();
            let checked = worker
                .request_typed(json!({"op":"check"}), deadline)
                .map_err(|failure| {
                    failure.with_context(|reason| {
                        format!(
                            "edge checks, variant {}: {reason}",
                            variant_name(parsed, index)
                        )
                    })
                });
            let primary_cost = validation_start.elapsed();
            primary_check_costs[index] = primary_cost;
            checks_exhausted_budget |= matches!(mode, Mode::Quick) && Instant::now() >= deadline;
            if let Some(details) = &mut report.execution {
                details.validation_ms += primary_cost.as_secs_f64() * 1000.0;
            }
            let result = checked?;
            let values = result["checks"]
                .as_array()
                .ok_or("missing correctness results")?;
            if index == 0
                && let Some(reason) = must_differ_failure(values, must_differ)
            {
                return Ok((
                    None,
                    None,
                    Some(Error::invalid(format!("inputs.{reason} for the original"))),
                ));
            }
            if let Some(seed) = backend.second_seed() {
                let secondary_start = Instant::now();
                let c = backend
                    .command_seed(index, code, root, parsed, seed)
                    .map_err(|error| error.to_string())?;
                let mut secondary = Worker::spawn(c)?;
                secondary.request_cap = request_cap;
                if index == 0 {
                    secondary.unresolved_name = Arc::clone(&original_unresolved);
                    secondary.timeout_kind = Arc::clone(&original_timed_out);
                }
                let secondary_ready = secondary.receive_typed(deadline)?;
                if secondary_ready["unsupported"] == true
                    || secondary_ready["unavailable"] == true
                    || secondary_ready["invalid"] == true
                {
                    return Ok((None, None, Some(backend.startup_error(&secondary_ready))));
                }
                if secondary_ready["ready"] != true {
                    return Err("Python secondary correctness worker not ready".into());
                }
                if secondary_ready["interpreter_settings"] != ready["interpreter_settings"] {
                    return Err("Python interpreter settings depend on hash seed".into());
                }
                if let Some(details) = &mut report.execution {
                    details.startup_ms += secondary_start.elapsed().as_secs_f64() * 1000.0;
                }
                let seed_start = Instant::now();
                let repeated = secondary.request_typed(json!({"op":"check"}), deadline);
                checks_exhausted_budget |=
                    matches!(mode, Mode::Quick) && Instant::now() >= deadline;
                let repeated = repeated?;
                if let Some(details) = &mut report.execution {
                    details.validation_ms += seed_start.elapsed().as_secs_f64() * 1000.0;
                }
                secondary.finish()?;
                if repeated["checks"] != result["checks"] {
                    return Err("Python outcome depends on hash seed".into());
                }
            }
            if index == 0
                && let Some(details) = &mut report.execution
            {
                details.scaling = result["scaling"].clone();
                details.input_types = result
                    .get("input_types")
                    .ok_or("missing generator types")?
                    .clone();
                crate::json_input::sort_keys(
                    &mut details.scaling,
                    parsed.manifest.language == "python",
                );
                crate::json_input::sort_keys(
                    &mut details.input_types,
                    parsed.manifest.language == "python",
                );
            }
            if index == 0 {
                let unscaled = result["scaling"]["status"] == "unscaled";
                report.verdict_basis = Some(if unscaled { "unscaled" } else { "scaled" });
                report.memo_sensitive = result["scaling"]["memo_sensitive"].as_bool();
                report.verdict_note = if backend.sqlite() {
                    Some(
                        "fixed SQLite template: the gain is measured at this template's data size only",
                    )
                } else {
                    unscaled
                        .then_some("no input scaling: the gain is measured at a single input size")
                };
            }
            if index == 0 && !original_unresolved.load(Ordering::Relaxed) {
                // Replay in a fresh, untimed original and keep it for oracle
                // requests only. Diagnostics use fresh actors. Every timed
                // actor starts with one ordinary correctness pass.
                let reference_start = Instant::now();
                let reference_root = root.join("reference");
                fs::create_dir(&reference_root).map_err(|error| error.to_string())?;
                let mut command = backend
                    .command(0, code, &reference_root, parsed)
                    .map_err(|error| error.to_string())?;
                command
                    .current_dir(root)
                    .env("HOME", root)
                    .env("TMPDIR", root);
                let mut reference = backend.spawn(0, command)?;
                reference.request_cap = request_cap;
                reference.unresolved_name = Arc::clone(&original_unresolved);
                reference.timeout_kind = Arc::clone(&original_timed_out);
                let reference_ready = reference.receive_typed(deadline)?;
                if reference_ready["ready"] != true {
                    return Ok((None, None, Some(backend.startup_error(&reference_ready))));
                }
                if reference_ready["sqlite"] != ready["sqlite"]
                    || reference_ready["interpreter_settings"] != ready["interpreter_settings"]
                {
                    return Err("original replay runtime settings differ".into());
                }
                let reference_startup_cost = reference_start.elapsed();
                let repeat_start = Instant::now();
                reference.trace = crate::timing_trace::actor("oracle", None, 0);
                let repeated = reference.request_typed(json!({"op":"check"}), deadline);
                checks_exhausted_budget |=
                    matches!(mode, Mode::Quick) && Instant::now() >= deadline;
                if let Some(details) = &mut report.execution {
                    details.startup_ms += reference_startup_cost.as_secs_f64() * 1000.0;
                    details.validation_ms += repeat_start.elapsed().as_secs_f64() * 1000.0;
                }
                let repeated = repeated.map_err(|failure| {
                    failure.with_context(|reason| {
                        format!("repeatability checks, variant original: {reason}")
                    })
                })?;
                let repeated = repeated["checks"]
                    .as_array()
                    .ok_or("missing repeatability results")?;
                non_repeatable_case =
                    first_non_repeatable_check(values, repeated).map(str::to_owned);
                reference_worker = Some(reference);
            }
            Ok((Some(worker), Some(values.clone()), None))
        })();
        if let Some(details) = &mut report.execution {
            details.startup_ms += startup_elapsed
                .unwrap_or_else(|| worker_start.elapsed())
                .as_secs_f64()
                * 1000.0;
        }
        let startup_expired = matches!(manifest.language.as_str(), "python" | "sqlite")
            && matches!(mode, Mode::Quick)
            && !checks_started
            && matches!(&evaluated, Err(ExecutionFailure::Budget(_)));
        interpreter_startup_exhausted |= startup_expired;
        let evaluated = evaluated.map_err(|failure| {
            if startup_expired {
                failure.with_context(|reason| format!("{INTERPRETER_STARTUP_EXHAUSTED}: {reason}"))
            } else {
                failure
            }
        });
        match evaluated {
            Ok((worker, values, unsupported)) => {
                if let Some(error) = unsupported {
                    // A refused SQLite candidate statement fails alone; the
                    // original's refusal (and every other backend's) aborts.
                    if index == 0 || !backend.sqlite() {
                        return Err(error);
                    }
                    let candidate = &mut report.candidates[index - 1];
                    candidate.status = "failed";
                    candidate.reason = Some(error.message.clone());
                    candidate.measurements.edge_cases_failed.push(error.message);
                    workers.push(None);
                    checks.push(None);
                    continue;
                }
                if index == 0
                    && let Some(case) = non_repeatable_case
                {
                    report.record_original_not_repeatable(&case);
                    drop(worker);
                    drop(reference_worker);
                    if let Some(details) = &mut report.execution {
                        details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
                    }
                    report.validate_runtime_sources()?;
                    return Ok(report);
                }
                workers.push(worker);
                checks.push(values);
            }
            Err(ExecutionFailure::Budget(reason)) => {
                if index == 0 {
                    report.quick_budget_reached = matches!(mode, Mode::Quick);
                    let context = pre_sampling_budget_reason(
                        checks_exhausted_budget,
                        interpreter_startup_exhausted,
                    ).unwrap_or("evaluation budget reached: correctness checks incomplete; original retained");
                    report.decision = selection::Decision::original(context);
                    report.original_measurements.sampling_status =
                        Some(format!("{context}: {reason}"));
                    for c in &mut report.candidates {
                        c.reason = Some(context.to_owned());
                        c.not_selected_reason = c.reason.clone();
                    }
                    if let Some(details) = &mut report.execution {
                        details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
                    }
                    report.validate_runtime_sources()?;
                    return Ok(report);
                }
                let candidate = &mut report.candidates[index - 1];
                let reason = format!("evaluation budget reached: {reason}");
                candidate.measurements.sampling_status = Some(reason.clone());
                candidate.reason = Some(reason);
                workers.push(None);
                checks.push(None);
            }
            Err(failure) if index == 0 => {
                let reason = failure.into_reason();
                if reason.contains("Python outcome depends on hash seed") {
                    return Err(Error::new(ExitCode::Unsupported, reason));
                }
                if reason.contains(" requires built-in ")
                    || reason.contains("package module not supported:")
                    || reason.contains("package dependency not supported:")
                {
                    return Err(unavailable(reason));
                }
                let unresolved = original_unresolved.load(Ordering::Relaxed);
                report.decision =
                    if !unresolved && original_timed_out.load(Ordering::SeqCst) != TIMEOUT_NONE {
                        baseline_timeout(
                            parsed,
                            mode,
                            &reason,
                            original_timed_out.load(Ordering::SeqCst),
                        )
                    } else {
                        selection::Decision::original(if unresolved {
                            "original has an unresolved name: the measured context is incomplete"
                        } else {
                            "baseline_execution_failed"
                        })
                    };
                report.original_measurements.edge_cases_failed.push(reason);
                let not_evaluated = if report.decision.reason == BASELINE_TIMEOUT {
                    "baseline timed out"
                } else {
                    "baseline execution failed"
                };
                for c in &mut report.candidates {
                    c.status = "not evaluated";
                    c.reason = Some(not_evaluated.to_owned());
                    c.not_selected_reason = c.reason.clone();
                }
                if let Some(details) = &mut report.execution {
                    details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
                }
                report.validate_runtime_sources()?;
                return Ok(report);
            }
            Err(failure) => {
                let reason = failure.into_reason();
                let candidate = &mut report.candidates[index - 1];
                candidate.status = "failed";
                candidate.reason = Some(reason.clone());
                candidate.measurements.edge_cases_failed.push(reason);
                workers.push(None);
                checks.push(None);
            }
        }
    }
    let baseline = checks[0]
        .as_ref()
        .ok_or_else(|| Error::new(ExitCode::Internal, "missing baseline checks"))?;
    report.original_measurements.edge_cases_passed = Some(baseline.len() as u64);
    report.original_measurements.check_digest = Some(crate::diagnostics::digest(
        &String::from_utf8(crate::json_input::canonical(
            &Value::Array(baseline.clone()),
            false,
        )?)
        .expect("JSON is UTF-8"),
    ));
    let original_refusal = if original_unresolved.load(Ordering::Relaxed) {
        Some("original has an unresolved name: the measured context is incomplete")
    } else if baseline.is_empty()
        || baseline
            .iter()
            .all(|check| matches!(check["kind"].as_str(), Some("throw" | "reject")))
    {
        Some("original fails on all inputs: nothing to compare")
    } else {
        None
    };
    if let Some(reason) = original_refusal {
        report.decision = selection::Decision::original(reason);
        report
            .original_measurements
            .edge_cases_failed
            .push(reason.into());
        for candidate in &mut report.candidates {
            candidate.status = "failed";
            candidate.reason = Some(reason.into());
            candidate.not_selected_reason = Some(reason.into());
        }
        report.validate_runtime_sources()?;
        return Ok(report);
    }
    let auxiliary = AuxiliaryWorkers {
        backend: &backend,
        codes: &codes,
        root,
        parsed,
        runtime_identity: &runtime_identity,
        request_cap,
    };
    for index in 1..workers.len() {
        let candidate = &mut report.candidates[index - 1];
        if let Some(results) = &checks[index] {
            candidate.measurements.check_digest = Some(crate::diagnostics::digest(
                &String::from_utf8(crate::json_input::canonical(
                    &Value::Array(results.clone()),
                    false,
                )?)
                .expect("JSON is UTF-8"),
            ));
            let pair_failure = must_differ_failure(results, must_differ);
            if let Some(reason) = &pair_failure {
                candidate
                    .measurements
                    .edge_cases_failed
                    .push(reason.clone());
            }
            let mut passed = 0;
            for (i, base) in baseline.iter().enumerate() {
                if results.get(i) == Some(base) {
                    passed += 1;
                } else if candidate.measurements.edge_cases_failed.len()
                    < crate::diagnostics::MAX_FAILURES
                {
                    let actual = results.get(i);
                    if actual.is_some_and(|actual| {
                        base["detail"].is_null() || actual["detail"].is_null()
                    }) {
                        diagnostics.push(MismatchDiagnostic::new(
                            index,
                            &candidate.measurements,
                            base["name"].as_str().unwrap_or("unknown").to_owned(),
                        ));
                    }
                    candidate
                        .measurements
                        .edge_cases_failed
                        .push(mismatch_preview(base, actual));
                }
            }
            candidate.measurements.edge_cases_passed = Some(passed);
            if !candidate.measurements.edge_cases_failed.is_empty()
                || results.len() != baseline.len()
            {
                candidate.status = "failed";
                candidate.reason = pair_failure.or_else(|| {
                    Some(
                        if baseline.iter().zip(results).any(|(base, actual)| {
                            base["hash"]["arguments"] != actual["hash"]["arguments"]
                        }) {
                            "mutates its arguments differently"
                        } else {
                            "output/error/mock-call mismatch (including aliasing)"
                        }
                        .to_owned(),
                    )
                });
                workers[index] = None;
            } else {
                candidate.status = "passed";
            }
        }
    }
    let original_source = comparable_source(
        codes[0].as_deref().expect("admitted original"),
        &manifest.language,
    );
    for (code, candidate) in codes.iter().skip(1).zip(&mut report.candidates) {
        if let Ok(code) = code.as_deref()
            && comparable_source(code, &manifest.language) == original_source
        {
            candidate.selection_ineligible_reason = Some("same executable source as original");
        }
    }
    // Reuse the same trusted repo copy/configuration that formatted candidates.
    if let (Some(style), Some(node)) = (&mut style, backend.node()) {
        for index in 1..workers.len() {
            if workers[index].is_some() {
                let checks = match style {
                    Ok(style) => style.checks(
                        &manifest.original.code,
                        &manifest.candidates[index - 1].code,
                        node,
                        deadline,
                    ),
                    Err(reason) => skipped_style(reason),
                };
                let failed = checks.iter().any(|c| c.status.starts_with("failed"));
                report.candidates[index - 1].style_checks = checks;
                if failed {
                    report.candidates[index - 1].status = "failed";
                    report.candidates[index - 1].reason =
                        Some("repository style checks found new diagnostics".to_owned());
                    workers[index] = None;
                }
            }
        }
    }
    // Scalar/unscaled workloads have one measurement point, not three
    // nominal sizes with the same amount of work. Keep the same oracle,
    // calibration, every-call checks, fresh inputs and final context checks.
    let sizes = if report.verdict_basis == Some("unscaled") {
        vec![sizes[0]]
    } else {
        sizes
    };
    let size_count = sizes.len();
    let count = workers.len();
    let mut samples = vec![vec![Vec::<f64>::new(); size_count]; count];
    let mut parent_samples = backend
        .native()
        .then(|| vec![vec![Vec::<f64>::new(); size_count]; count]);
    let mut native_samples = parent_samples
        .as_ref()
        .map(|_| vec![vec![Vec::<BatchMeasurement>::new(); size_count]; count]);
    let max_rounds = selection::maximum_samples(mode);
    let calibration_rounds = if matches!(mode, Mode::Quick) { 3 } else { 28 };
    let mut stopped_by_bounds = false;
    let mut iterations: Vec<usize> = sizes
        .iter()
        .map(|size| 8_usize.min((100_000 / size).max(1) as usize))
        .collect();
    let mut surviving: Vec<_> = workers.iter().map(Option::is_some).collect();
    let mut sampling_deadline = sampling_cutoff(deadline, &primary_check_costs, &surviving);
    let workload_batch = parsed
        .active_workload
        .then(|| crate::workload::Batch::new(&parsed.manifest.inputs.cases));
    let mut previous_round = Duration::ZERO;
    let mut budget_capped = Instant::now() >= sampling_deadline;
    checks_exhausted_budget |= matches!(mode, Mode::Quick) && budget_capped;
    let all_cached = workers
        .iter()
        .enumerate()
        .all(|(i, w)| w.is_none() || cache.hit(i));
    let mut sampling_location = String::new();
    let mut projected_points = Vec::new();
    // A shared count starts at the baseline target; the fastest body's work
    // floor can raise it within the slowest wall and input-memory caps.
    // Warm and measured calls all have fresh arguments and checked outcomes.
    'sampling: for round in 0..if all_cached { 0 } else { max_rounds + 2 } {
        sampling_location = format!(
            "{}, variant original, size index 0, case batch:{round} (before round)",
            if round < 2 { "calibration" } else { "timing" }
        );
        if Instant::now() >= sampling_deadline
            || sampling_deadline.saturating_duration_since(Instant::now())
                < previous_round.mul_f64(1.1)
        {
            budget_capped = true;
            break;
        }
        let round_start = Instant::now();
        let estimate_round = round == 1 && matches!(mode, Mode::Precise);
        let mut stable = true;
        let active: Vec<usize> = (0..count).filter(|i| workers[*i].is_some()).collect();
        if active.is_empty() {
            break;
        }
        for size_index in 0..size_count {
            if Instant::now() >= sampling_deadline {
                sampling_location = format!(
                    "{}, variant original, size index {size_index}, case batch:{round} (before dispatch)",
                    if round < 2 { "calibration" } else { "timing" }
                );
                budget_capped = true;
                break 'sampling;
            }
            if let Some(batch) = workload_batch {
                iterations[size_index] = batch.iterations(iterations[size_index]);
            }
            let size_start = estimate_round.then(Instant::now);
            let calls = iterations[size_index];
            let mut fastest_us = f64::INFINITY;
            let mut slowest_wall = 0.0_f64;
            sampling_location = format!(
                "{}, variant original, size index {size_index}, case batch:{round} oracle",
                if round < 2 { "calibration" } else { "timing" }
            );
            // The soft cutoff stops new work. Finish admitted protocol exchanges
            // within the unchanged hard deadline, avoiding a late reply poisoning
            // the reserved post-timing checks.
            let expected = match reference_worker
                .as_mut()
                .ok_or_else(|| ExecutionFailure::from("baseline worker unavailable"))
                .and_then(|worker| {
                    worker.request_typed(
                        json!({"op":"oracle","index":size_index,"batch":round,"count":calls}),
                        deadline,
                    )
                }) {
                Ok(value) => value["hashes"].as_array().unwrap().clone(),
                Err(ExecutionFailure::Budget(_)) => {
                    budget_capped = true;
                    break 'sampling;
                }
                Err(failure) => {
                    report.original_measurements.sampling_status =
                        Some(format!("{sampling_location}: {}", failure.into_reason()));
                    workers[0] = None;
                    reference_worker = None;
                    break 'sampling;
                }
            };
            let oracle_wall = size_start.map(|start| start.elapsed());
            let mut observed = vec![None; count];
            for offset in 0..active.len() {
                let index = active[(round + offset) % active.len()];
                sampling_location = format!(
                    "{}, variant {}, size index {size_index}, case batch:{round}",
                    if round < 2 { "calibration" } else { "timing" },
                    variant_name(parsed, index)
                );
                if Instant::now() >= sampling_deadline {
                    budget_capped = true;
                    break 'sampling;
                }
                if cache.hit(index) && !(index == 0 && round < 2) {
                    continue;
                }
                if let Some(worker) = &mut workers[index] {
                    match sample_batch(
                        worker,
                        size_index,
                        round,
                        &expected,
                        deadline,
                        parent_samples.is_some(),
                    ) {
                        Ok(measured) => {
                            let us = measured.body_us;
                            let wall_per_call = measured.work_wall_us;
                            observed[index] = Some(measured);
                            if round < 2 {
                                fastest_us = fastest_us.min(us);
                                slowest_wall = slowest_wall.max(wall_per_call);
                            }
                            if index == 0 && round < 2 {
                                let wall_cap = sampling_deadline
                                    .saturating_duration_since(Instant::now())
                                    .as_secs_f64()
                                    * 1e6
                                    / ((calibration_rounds + 2 - round)
                                        * size_count
                                        * (active.len() + 1))
                                        as f64
                                    * 0.6;
                                iterations[size_index] = calibrate_iterations(
                                    us,
                                    wall_per_call,
                                    sizes[size_index],
                                    wall_cap,
                                )
                                .min(
                                    ((if matches!(mode, Mode::Quick) {
                                        2_000.0
                                    } else {
                                        20_000.0
                                    }) / us)
                                        .ceil()
                                        .max(1.0) as usize,
                                );
                            }
                            if round >= 2 {
                                samples[index][size_index].push(us);
                            }
                            if index == 0 {
                                report.original_measurements.timed_calls_checked +=
                                    expected.len() as u64;
                            } else {
                                report.candidates[index - 1]
                                    .measurements
                                    .timed_calls_checked += expected.len() as u64;
                            }
                        }
                        Err(ExecutionFailure::Budget(_)) => {
                            budget_capped = true;
                            break 'sampling;
                        }
                        Err(failure) => {
                            let failure = failure
                                .with_context(|reason| format!("{sampling_location}: {reason}"));
                            let (reason, mismatch) = match failure {
                                ExecutionFailure::Mismatch { reason, diagnostic } => {
                                    (reason, diagnostic)
                                }
                                other => (other.into_reason(), None),
                            };
                            workers[index] = None;
                            surviving[index] = false;
                            sampling_deadline =
                                sampling_cutoff(deadline, &primary_check_costs, &surviving);
                            if index == 0 {
                                report.original_measurements.sampling_status = Some(reason);
                                break 'sampling;
                            }
                            let candidate = &mut report.candidates[index - 1];
                            candidate.status = "failed";
                            candidate.reason = Some(reason.clone());
                            if let Some(name) = mismatch {
                                diagnostics.push(MismatchDiagnostic::new(
                                    index,
                                    &candidate.measurements,
                                    name,
                                ));
                            }
                            candidate.measurements.edge_cases_failed.push(reason);
                        }
                    }
                }
                if workers[index].is_some() && round >= 2 {
                    stable &= summarize(sizes[size_index], &samples[index][size_index])
                        .is_some_and(|t| {
                            (t.confidence_us.upper - t.confidence_us.lower) / t.median_us <= 0.05
                        });
                }
            }
            if let Some(oracle) = oracle_wall {
                projected_points.push(RoundProjection {
                    oracle,
                    calls,
                    variant_wall_us: observed.iter().map(|v| v.map(|m| m.work_wall_us)).collect(),
                });
            }
            if round >= 2
                && let (Some(parent), Some(native)) = (&mut parent_samples, &mut native_samples)
            {
                for (index, measured) in observed.into_iter().enumerate() {
                    if let Some(measured) = measured {
                        native[index][size_index].push(measured);
                    }
                }
                refresh_native_parent_size(native, parent, size_index);
                for index in &active {
                    stable &= summarize(sizes[size_index], &parent[*index][size_index])
                        .is_some_and(|timing| {
                            (timing.confidence_us.upper - timing.confidence_us.lower)
                                / timing.median_us
                                <= 0.05
                        });
                }
            }
            if round < 2 && fastest_us.is_finite() {
                let wall_cap = sampling_deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    * 1e6
                    / ((calibration_rounds + 2 - round) * size_count * (active.len() + 1)) as f64
                    * 0.6;
                // All variants retain identical inputs/counts. The fastest
                // measured body needs useful work too; the slowest wall cost
                // and existing input-memory budget bound any increase.
                iterations[size_index] = amortize_iterations(
                    iterations[size_index],
                    MIN_FAST_SAMPLE_WORK_US,
                    fastest_us,
                    slowest_wall,
                    sizes[size_index],
                    wall_cap,
                );
            }
        }
        if estimate_round && workers[0].is_some() {
            let next_calls: Vec<_> = iterations
                .iter()
                .map(|&count| workload_batch.map_or(count, |batch| batch.iterations(count)))
                .collect();
            let sampled: Vec<_> = workers
                .iter()
                .enumerate()
                .map(|(i, w)| w.is_some() && !cache.hit(i))
                .collect();
            let post_checks = post_check_reserve(&primary_check_costs, &surviving);
            if report.record_runtime_estimate(
                start.elapsed() + post_checks,
                project_round(&projected_points, &next_calls, &sampled),
            ) {
                drop(workers);
                drop(reference_worker);
                let details = report.execution.as_mut().unwrap();
                details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
                details.calibrated_iterations_per_size = next_calls;
                report.validate_runtime_sources()?;
                return Ok(report);
            }
        }
        previous_round = round_start.elapsed();
        let decided = if round > selection::minimum_samples(mode) {
            let active: Vec<_> = workers
                .iter()
                .enumerate()
                .map(|(i, worker)| {
                    worker.is_some()
                        && (i == 0
                            || report.candidates[i - 1]
                                .selection_ineligible_reason
                                .is_none())
                })
                .collect();
            cache.sampling_decided(&active, &samples, &sizes, manifest.thresholds)
                && parent_samples.as_ref().is_none_or(|parent| {
                    cache.sampling_decided(&active, parent, &sizes, manifest.thresholds)
                })
        } else {
            false
        };
        if round > selection::minimum_samples(mode) && (stable || decided) {
            stopped_by_bounds = decided && !stable;
            break;
        }
    }
    if budget_capped || native_samples.is_some() {
        retain_complete_rounds(
            &mut samples,
            &workers
                .iter()
                .enumerate()
                .map(|(i, w)| w.is_some() && !cache.hit(i))
                .collect::<Vec<_>>(),
        );
    }
    if let (Some(parent), Some(native)) = (&mut parent_samples, &mut native_samples) {
        for (variant, body) in native.iter_mut().zip(&samples) {
            for (size, body) in variant.iter_mut().zip(body) {
                size.truncate(body.len());
            }
        }
        for size_index in 0..size_count {
            refresh_native_parent_size(native, parent, size_index);
        }
    }
    report
        .execution
        .as_mut()
        .unwrap()
        .calibrated_iterations_per_size = iterations.to_vec();
    // Repeat checks on the SAME contexts, not new ones: state introduced by
    // checks/timing cannot silently turn into a later wrong result.
    for index in 0..workers.len() {
        if let Some(worker) = &mut workers[index] {
            let response = if Instant::now() >= deadline {
                Err(ExecutionFailure::Budget(
                    "size index n/a, case initialization: evaluation wall-clock budget exhausted"
                        .into(),
                ))
            } else {
                worker.request_checked(json!({"op":"check"}), deadline, "checks", baseline)
            };
            let repeated = response.and_then(|v| {
                if v["checks"].as_array() == Some(baseline) {
                    Ok(())
                } else {
                    let actual = v["checks"].as_array();
                    let i = baseline
                        .iter()
                        .enumerate()
                        .find(|(i, b)| actual.and_then(|a| a.get(*i)) != Some(*b))
                        .map_or(0, |(i, _)| i);
                    if index > 0
                        && actual
                            .and_then(|checks| checks.get(i))
                            .is_some_and(|actual| {
                                baseline[i]["detail"].is_null() || actual["detail"].is_null()
                            })
                    {
                        diagnostics.push(MismatchDiagnostic::new(
                            index,
                            &report.candidates[index - 1].measurements,
                            baseline[i]["name"].as_str().unwrap_or("unknown").to_owned(),
                        ));
                    }
                    let preview = mismatch_preview(&baseline[i], actual.and_then(|a| a.get(i)));
                    let mutation = actual.and_then(|a| a.get(i)).is_some_and(|v| {
                        v["hash"]["arguments"] != baseline[i]["hash"]["arguments"]
                    });
                    Err(if mutation {
                        format!("mutates its arguments differently; {preview}")
                    } else {
                        preview
                    }
                    .into())
                }
            });
            if let Err(reason) = repeated {
                if record_primary_postcheck_failure(&mut report, index, reason) {
                    budget_capped = true;
                } else {
                    workers[index] = None;
                }
            } else if index == 0 {
                report.original_measurements.post_timing_checks_passed = true;
            } else {
                report.candidates[index - 1]
                    .measurements
                    .post_timing_checks_passed = true;
            }
        }
    }
    if let Some(reference) = reference_worker.take() {
        reference.finish().map_err(unavailable)?;
    }
    // Join the bounded reader after killing the worker, so trailing unsolicited
    // frames are checked too, not ignored after the final useful response.
    for (index, slot) in workers.iter_mut().enumerate() {
        if let Some(worker) = slot.take()
            && let Err(reason) = worker.finish()
        {
            record_primary_finish_failure(&mut report, index, reason);
        }
    }
    // Complete the primary actors' same-context checks before spending the
    // remaining budget on any fresh confirmation. A pair never inherits the
    // original's primary history or another finalist's confirmation history.
    let confirmed_input = ConfirmationInputs {
        sizes: &sizes,
        mode,
        workload_batch,
        baseline,
        original_unresolved: &original_unresolved,
        original_timed_out: &original_timed_out,
    };
    let eligible = std::iter::once(
        !original_unresolved.load(Ordering::Relaxed)
            && report.original_measurements.post_timing_checks_passed
            && report.original_measurements.sampling_status.is_none(),
    )
    .chain(report.candidates.iter().map(|candidate| {
        candidate.status == "passed"
            && candidate.measurements.post_timing_checks_passed
            && candidate.selection_ineligible_reason.is_none()
    }))
    .collect::<Vec<_>>();
    let order = cache.confirmation_order(&eligible, &samples, &sizes, manifest.thresholds);
    let deadlines = crate::cache::confirmation_deadlines(Instant::now(), deadline, order.len());
    for (index, pair_deadline) in order.into_iter().zip(deadlines) {
        let mut progress = ConfirmationProgress {
            iterations: sizes
                .iter()
                .map(|size| 8_usize.min((100_000 / size).max(1) as usize))
                .collect(),
            calibrated: false,
            checked: [0, 0],
            budget_capped: false,
        };
        let result = confirm_cached_pair(
            &auxiliary,
            index,
            &confirmed_input,
            pair_deadline,
            &mut progress,
        );
        budget_capped |= progress.budget_capped;
        report.original_measurements.timed_calls_checked += progress.checked[0];
        let candidate = &mut report.candidates[index - 1];
        candidate.measurements.timed_calls_checked += progress.checked[1];
        let mut confirmation = match result {
            Ok(confirmation) => confirmation,
            Err(failure) => {
                match record_confirmation_failure(
                    &mut report,
                    index,
                    failure,
                    progress.calibrated.then_some(progress.iterations),
                    &mut diagnostics,
                ) {
                    ConfirmationFailureAction::Budget => budget_capped = true,
                    ConfirmationFailureAction::BaselineInvalid => break,
                    ConfirmationFailureAction::CandidateInvalid => (),
                }
                continue;
            }
        };
        if progress.calibrated {
            confirmation.calibrated_iterations_per_size = progress.iterations;
        }
        let budget_incomplete =
            progress.budget_capped && confirmation.samples < selection::minimum_samples(mode);
        candidate.record_cache_confirmation(confirmation, budget_incomplete);
    }
    // Diagnostic reruns are optional/report-only and run last: they cannot
    // shift the oracle's state, warm the measured actors, or use their budget.
    for diagnostic in diagnostics {
        if Instant::now() >= deadline {
            break;
        }
        let detail = diagnostic.run(&auxiliary, deadline);
        diagnostic.record(&mut report, detail);
    }
    if original_unresolved.load(Ordering::Relaxed) {
        let reason = "original has an unresolved name: the measured context is incomplete";
        report.decision = selection::Decision::original(reason);
        report
            .original_measurements
            .edge_cases_failed
            .push(reason.to_owned());
        report.original_measurements.post_timing_checks_passed = false;
        report.original_measurements.sampling_status = Some(reason.to_owned());
        for candidate in &mut report.candidates {
            candidate.status = "failed";
            candidate.reason = Some(reason.to_owned());
            candidate.not_selected_reason = candidate.reason.clone();
        }
        if let Some(details) = &mut report.execution {
            details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        }
        report.validate_runtime_sources()?;
        return Ok(report);
    }
    fn measurements(
        target: &mut Measurements,
        samples: &[Vec<f64>],
        sizes: &[u64],
        mode: Mode,
        stopped_by_bounds: bool,
    ) {
        target.timings_per_size = samples
            .iter()
            .zip(sizes)
            .filter_map(|(s, size)| summarize(*size, s))
            .collect();
        target.samples_per_size = samples.iter().map(Vec::len).collect();
        target.confidence_level = selection::confidence_level(&target.timings_per_size);
        if target.sampling_status.is_none() {
            target.sampling_status = Some(
                if target.timings_per_size.len() != sizes.len() {
                    "insufficient samples"
                } else if matches!(mode, Mode::Quick) {
                    "quick: 3 samples; exploratory 75% median range"
                } else if target
                    .timings_per_size
                    .last()
                    .is_some_and(selection::interval_resolved)
                {
                    "stable: median interval half-width <=5%"
                } else {
                    if stopped_by_bounds {
                        "bound decision resolved; median interval wider than 5%"
                    } else {
                        "round cap reached: median interval wider than 5%"
                    }
                }
                .to_owned(),
            );
        }
    }
    let baseline_eligible = original_timing_eligible(&report);
    measurements(
        &mut report.original_measurements,
        &samples[0],
        &sizes,
        mode,
        stopped_by_bounds,
    );
    if baseline_eligible {
        cache.apply(0, &mut report.original_measurements);
    }
    if let Some(parent) = &parent_samples {
        report.original_measurements.parent_wall_timings_per_size = parent[0]
            .iter()
            .zip(&sizes)
            .filter_map(|(values, size)| summarize(*size, values))
            .collect();
    }
    let mut evaluations = Vec::new();
    for index in 1..count {
        let candidate = &mut report.candidates[index - 1];
        measurements(
            &mut candidate.measurements,
            &samples[index],
            &sizes,
            mode,
            stopped_by_bounds,
        );
        if candidate.status == "passed" && candidate.measurements.post_timing_checks_passed {
            cache.apply(index, &mut candidate.measurements);
        }
        let mut parent_passed = true;
        if let Some(parent) = &parent_samples {
            candidate.measurements.parent_wall_timings_per_size = parent[index]
                .iter()
                .zip(&sizes)
                .filter_map(|(values, size)| summarize(*size, values))
                .collect();
            let measured = Evaluation {
                id: candidate.id.to_owned(),
                passed: candidate.status == "passed"
                    && candidate.measurements.post_timing_checks_passed,
                timings: candidate.measurements.parent_wall_timings_per_size.clone(),
            };
            if let Some(native) = &native_samples
                && let Some(upper) = native_phase_upper_bounds(&native[0][size_count - 1])
                && let (Some(base), Some(timing)) = (
                    report
                        .original_measurements
                        .parent_wall_timings_per_size
                        .last(),
                    measured.timings.last(),
                )
            {
                candidate.measurements.native_gain_floor = crate::report::NativeGainFloor::new(
                    base,
                    timing,
                    manifest.thresholds,
                    mode,
                    native_excess_median(&native[index][size_count - 1], &upper),
                )
                .and_then(|floor| {
                    floor.with_phase_excess(native_phase_excess_medians(
                        &native[index][size_count - 1],
                        &upper,
                    ))
                });
            }
            parent_passed = native_wall_qualifies(
                &report.original_measurements.parent_wall_timings_per_size,
                &measured,
                manifest.thresholds,
                mode,
            );
            if !parent_passed
                && candidate.status == "passed"
                && candidate.selection_ineligible_reason.is_none()
            {
                candidate.reason =
                    Some("parent-measured batch walls do not confirm the required gain".to_owned());
            }
        }
        evaluations.push(Evaluation {
            id: candidate.id.to_owned(),
            passed: candidate.status == "passed"
                && candidate.measurements.post_timing_checks_passed
                && parent_passed
                && candidate.selection_ineligible_reason.is_none(),
            timings: candidate.measurements.timings_per_size.clone(),
        });
    }
    let baseline_sampling_timeout = report
        .original_measurements
        .sampling_status
        .as_deref()
        .filter(|_| !baseline_eligible && original_timed_out.load(Ordering::SeqCst) != TIMEOUT_NONE)
        .map(str::to_owned);
    if let Some(reason) = baseline_sampling_timeout {
        report.decision = baseline_timeout(
            parsed,
            mode,
            &reason,
            original_timed_out.load(Ordering::SeqCst),
        );
    } else {
        report.decision = select_timing(
            &report,
            baseline_eligible,
            size_count,
            &cache,
            &evaluations,
            manifest.thresholds,
            || {
                pre_sampling_budget_reason(checks_exhausted_budget, interpreter_startup_exhausted)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        baseline_incomplete_reason(
                            report.original_measurements.sampling_status.as_deref(),
                            budget_capped,
                            &sampling_location,
                        )
                    })
            },
        );
    }
    if parsed.manifest.candidates.is_empty() && report.decision.reason == "no_qualifying_candidate"
    {
        report.decision = selection::Decision::original("no_candidates");
    }
    for (offset, (candidate, evaluation)) in
        report.candidates.iter_mut().zip(&evaluations).enumerate()
    {
        if candidate.id == report.decision.winner {
            candidate.status = "winner";
            candidate.reason = Some(report.decision.reason.clone());
        } else {
            candidate.not_selected_reason = candidate
                .reason
                .clone()
                .or_else(|| candidate.selection_ineligible_reason.map(str::to_owned))
                .or_else(|| {
                    if budget_capped
                        && (evaluation.timings.len() != size_count
                            || report.original_measurements.timings_per_size.len() != size_count)
                    {
                        return Some("budget reached".into());
                    }
                    if report
                        .decision
                        .reason
                        .starts_with("baseline_timing_incomplete")
                        || report.decision.reason == BASELINE_TIMEOUT
                    {
                        return Some(report.decision.reason.clone());
                    }
                    cache
                        .cached_not_selected_reason(
                            offset + 1,
                            &candidate.measurements,
                            &report.original_measurements.timings_per_size,
                            evaluation,
                            parsed.manifest.thresholds,
                            &report.decision,
                        )
                        .or_else(|| {
                            selection::not_selected_reason(
                                &report.original_measurements.timings_per_size,
                                evaluation,
                                parsed.manifest.thresholds,
                                &report.decision,
                                mode,
                            )
                        })
                });
            candidate.reason = candidate.not_selected_reason.clone(); // Keep existing report consumers working.
        }
    }
    drop(workers);
    if budget_capped {
        report.quick_budget_reached = matches!(mode, Mode::Quick);
        if baseline_eligible && !report.original_measurements.from_cache {
            report.original_measurements.sampling_status = Some(if interpreter_startup_exhausted {
                INTERPRETER_STARTUP_EXHAUSTED.to_owned()
            } else if checks_exhausted_budget {
                CHECKS_EXHAUSTED.to_owned()
            } else {
                format!("{sampling_location}: evaluation budget reached; retained complete rounds")
            });
        }
        for candidate in &mut report.candidates {
            if candidate.status == "passed" && !candidate.measurements.from_cache {
                candidate.measurements.sampling_status = Some(if checks_exhausted_budget {
                    CHECKS_EXHAUSTED.to_owned()
                } else {
                    format!(
                        "{sampling_location}: evaluation budget reached; retained complete rounds"
                    )
                });
            }
        }
    }
    if let Some(details) = &mut report.execution {
        details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    }
    report.refresh_timing_sources(&cache);
    report.validate_runtime_sources()?;
    cache.store(&report);
    Ok(report)
}

// A shared cutoff leaves checks incomplete; it is not an observed difference
// (or a worker's own request/CPU timeout). All three still preclude a winner
// for this actor, and the caller finalizes even actors which ran out of time.
fn record_primary_postcheck_failure(
    report: &mut Report<'_>,
    index: usize,
    failure: ExecutionFailure,
) -> bool {
    let budget = matches!(failure, ExecutionFailure::Budget(_));
    let variant = if index == 0 {
        "original"
    } else {
        report.candidates[index - 1].id
    };
    let context = if budget {
        "evaluation budget reached: "
    } else {
        ""
    };
    let reason = format!(
        "post-timing checks, variant {variant}: {context}{}",
        failure.into_reason()
    );
    if index == 0 {
        report.original_measurements.sampling_status = Some(reason);
    } else {
        let candidate = &mut report.candidates[index - 1];
        candidate.reason = Some(reason.clone());
        if budget {
            candidate.status = "not evaluated";
            candidate.measurements.sampling_status = Some(reason);
        } else {
            candidate.status = "failed";
            candidate.measurements.edge_cases_failed.push(reason);
        }
    }
    budget
}

pub(crate) fn record_primary_finish_failure(report: &mut Report<'_>, index: usize, reason: String) {
    if index == 0 {
        report.original_measurements.post_timing_checks_passed = false;
        report.original_measurements.sampling_status = Some(reason);
    } else {
        let candidate = &mut report.candidates[index - 1];
        candidate.measurements.post_timing_checks_passed = false;
        candidate.status = "failed";
        candidate.reason = Some(reason);
    }
}

fn original_timing_eligible(report: &Report<'_>) -> bool {
    report.original_measurements.post_timing_checks_passed
        && report.original_measurements.sampling_status.is_none()
}

fn select_timing(
    report: &Report<'_>,
    baseline_eligible: bool,
    size_count: usize,
    cache: &crate::cache::Session,
    evaluations: &[Evaluation],
    thresholds: crate::manifest::Thresholds,
    incomplete_reason: impl FnOnce() -> String,
) -> selection::Decision {
    let original = &report.original_measurements.timings_per_size;
    if !baseline_eligible || original.len() != size_count {
        return selection::Decision::original(&format!(
            "baseline_timing_incomplete: {}",
            incomplete_reason()
        ));
    }
    cache.select(
        original,
        evaluations,
        &report
            .candidates
            .iter()
            .map(|c| &c.measurements)
            .collect::<Vec<_>>(),
        thresholds,
    )
}

fn variant_name(parsed: &ParsedManifest, index: usize) -> &str {
    if index == 0 {
        "original"
    } else {
        &parsed.manifest.candidates[index - 1].id
    }
}
struct AuxiliaryWorkers<'a> {
    backend: &'a Backend,
    codes: &'a [Result<String, Error>],
    root: &'a Path,
    parsed: &'a ParsedManifest,
    runtime_identity: &'a Value,
    request_cap: Duration,
}
impl AuxiliaryWorkers<'_> {
    fn spawn(
        &self,
        directory: &Path,
        role: &'static str,
        pair: Option<usize>,
        index: usize,
        deadline: Instant,
    ) -> Result<Worker, ExecutionFailure> {
        if Instant::now() >= deadline {
            return Err(ExecutionFailure::Budget(
                "evaluation wall-clock budget exhausted".into(),
            ));
        }
        fs::create_dir(directory).map_err(|e| e.to_string())?;
        let code = self.codes[index].as_ref().map_err(|e| e.to_string())?;
        let mut command = self
            .backend
            .command(index, code, directory, self.parsed)
            .map_err(|e| e.to_string())?;
        command
            .current_dir(self.root)
            .env("HOME", self.root)
            .env("TMPDIR", self.root);
        let mut worker = self.backend.spawn(index, command)?;
        worker.request_cap = self.request_cap;
        let ready = worker.receive_typed(deadline)?;
        if ready["ready"] != true {
            return Err(self.backend.startup_error(&ready).message.into());
        }
        if ready["sqlite"] != self.runtime_identity["sqlite"]
            || ready["interpreter_settings"] != self.runtime_identity["interpreter_settings"]
        {
            return Err("auxiliary worker runtime settings differ".into());
        }
        worker.trace = crate::timing_trace::actor(role, pair, index);
        Ok(worker)
    }
}
struct ConfirmationInputs<'a> {
    sizes: &'a [u64],
    mode: Mode,
    workload_batch: Option<crate::workload::Batch>,
    baseline: &'a [Value],
    original_unresolved: &'a Arc<AtomicBool>,
    original_timed_out: &'a Arc<AtomicU8>,
}
struct ConfirmationProgress {
    iterations: Vec<usize>,
    calibrated: bool,
    checked: [u64; 2],
    budget_capped: bool,
}
#[derive(Debug, PartialEq, Eq)]
enum ConfirmationFailureAction {
    Budget,
    BaselineInvalid,
    CandidateInvalid,
}
fn record_confirmation_failure(
    report: &mut Report<'_>,
    index: usize,
    (variant, failure): (usize, ExecutionFailure),
    iterations: Option<Vec<usize>>,
    diagnostics: &mut Vec<MismatchDiagnostic>,
) -> ConfirmationFailureAction {
    let candidate = &mut report.candidates[index - 1];
    let (reason, diagnostic, budget) = match failure {
        ExecutionFailure::Budget(_) => ("budget reached".into(), None, true),
        ExecutionFailure::Error(reason) => (reason, None, false),
        ExecutionFailure::Mismatch { reason, diagnostic } => (reason, diagnostic, false),
    };
    let mut confirmation = crate::report::CacheConfirmation::incomplete(reason.clone());
    confirmation.calibrated_iterations_per_size = iterations.unwrap_or_default();
    candidate.record_cache_confirmation(confirmation, budget);
    if budget {
        return ConfirmationFailureAction::Budget;
    }
    let message = format!("cache confirmation: {reason}");
    if variant == 0 {
        report.original_measurements.sampling_status = Some(message);
        report.original_measurements.post_timing_checks_passed = false;
        ConfirmationFailureAction::BaselineInvalid
    } else {
        candidate.status = "failed";
        candidate.reason = Some(message);
        if let Some(name) = diagnostic {
            diagnostics.push(MismatchDiagnostic::new(
                index,
                &candidate.measurements,
                name,
            ));
        }
        candidate.measurements.edge_cases_failed.push(reason);
        ConfirmationFailureAction::CandidateInvalid
    }
}
/// Stage a whole all-size lap; a cutoff between any two dispatches returns
/// no measurements for that lap, even if earlier sizes have finished.
fn confirmation_lap<T, H, E, A: FnMut() -> bool>(
    size_count: usize,
    round: usize,
    mut admit: A,
    mut oracle: impl FnMut(usize) -> Result<H, E>,
    mut measure: impl FnMut(usize, usize, &H, &mut A) -> Result<Option<T>, E>,
) -> Result<Option<Vec<[T; 2]>>, E> {
    let mut points = Vec::with_capacity(size_count);
    for size in 0..size_count {
        if !admit() {
            return Ok(None);
        }
        let expected = oracle(size)?;
        let first = round % 2;
        if !admit() {
            return Ok(None);
        }
        let Some(a) = measure(size, first, &expected, &mut admit)? else {
            return Ok(None);
        };
        if !admit() {
            return Ok(None);
        }
        let Some(b) = measure(size, 1 - first, &expected, &mut admit)? else {
            return Ok(None);
        };
        points.push(if first == 0 { [a, b] } else { [b, a] });
    }
    Ok(Some(points))
}

type ConfirmationFailure = (usize, ExecutionFailure);

fn retain_confirmation_failure<T>(
    mut result: Result<T, ConfirmationFailure>,
    additional: impl IntoIterator<Item = ConfirmationFailure>,
) -> Result<T, ConfirmationFailure> {
    // Integrity/correctness failures outrank a deadline refusal. Within either
    // class prefer the original, whose failure invalidates every finalist.
    let priority = |(variant, failure): &ConfirmationFailure| {
        (
            matches!(failure, ExecutionFailure::Budget(_)),
            *variant != 0,
        )
    };
    for failure in additional {
        if result
            .as_ref()
            .err()
            .is_none_or(|error| priority(&failure) < priority(error))
        {
            result = Err(failure);
        }
    }
    result
}

fn confirm_cached_pair(
    auxiliary: &AuxiliaryWorkers<'_>,
    index: usize,
    input: &ConfirmationInputs<'_>,
    deadline: Instant,
    progress: &mut ConfirmationProgress,
) -> Result<crate::report::CacheConfirmation, ConfirmationFailure> {
    let primary_path = auxiliary
        .root
        .join(format!("confirmation-{index}-original"));
    let candidate_path = auxiliary
        .root
        .join(format!("confirmation-{index}-candidate"));
    let oracle_path = auxiliary.root.join(format!("confirmation-{index}-oracle"));
    let spawn = |directory, role, variant| {
        auxiliary
            .spawn(directory, role, Some(index), variant, deadline)
            .map_err(|failure| {
                (
                    variant,
                    failure.with_context(|reason| {
                        format!(
                            "startup, variant {}: {reason}",
                            variant_name(auxiliary.parsed, variant)
                        )
                    }),
                )
            })
    };
    let mut workers = Vec::with_capacity(3);
    let result = (|| {
        for (directory, role, variant) in [
            (&oracle_path, "oracle", 0),
            (&primary_path, "confirmation", 0),
            (&candidate_path, "confirmation", index),
        ] {
            let mut worker = spawn(directory, role, variant)?;
            if variant == 0 {
                worker.unresolved_name = Arc::clone(input.original_unresolved);
                worker.timeout_kind = Arc::clone(input.original_timed_out);
            }
            workers.push((variant, worker));
        }
        let [(_, oracle), (_, original), (_, candidate)] = workers.as_mut_slice() else {
            unreachable!("all three confirmation workers were started");
        };
        measure_cached_pair(
            auxiliary,
            index,
            input,
            deadline,
            progress,
            [oracle, original, candidate],
        )
    })();
    // Join every launched reader even if a later startup, check or batch
    // failed. Drop alone would discard an original's trailing protocol error.
    retain_confirmation_failure(
        result,
        workers.into_iter().filter_map(|(variant, worker)| {
            worker.finish().err().map(|reason| (variant, reason.into()))
        }),
    )
}

fn measure_cached_pair(
    auxiliary: &AuxiliaryWorkers<'_>,
    index: usize,
    input: &ConfirmationInputs<'_>,
    deadline: Instant,
    progress: &mut ConfirmationProgress,
    [oracle, original, candidate]: [&mut Worker; 3],
) -> Result<crate::report::CacheConfirmation, ConfirmationFailure> {
    let ConfirmationInputs {
        sizes,
        mode,
        workload_batch,
        baseline,
        ..
    } = *input;
    let thresholds = auxiliary.parsed.manifest.thresholds;
    let mut pair = [original, candidate];
    let check = |worker: &mut Worker, variant, phase| -> Result<Duration, ConfirmationFailure> {
        let started = Instant::now();
        let error = |failure: ExecutionFailure| {
            (
                variant,
                failure.with_context(|reason| {
                    format!(
                        "{phase}, variant {}: {reason}",
                        variant_name(auxiliary.parsed, variant)
                    )
                }),
            )
        };
        let check = worker
            .request_checked(json!({"op":"check"}), deadline, "checks", baseline)
            .map_err(error)?;
        let results = check["checks"]
            .as_array()
            .ok_or_else(|| error("missing check results".into()))?;
        if results.as_slice() != baseline {
            let case = first_non_repeatable_check(baseline, results).unwrap_or("unknown case");
            return Err(error(ExecutionFailure::Mismatch {
                reason: format!("correctness mismatch at {case}"),
                diagnostic: None,
            }));
        }
        Ok(started.elapsed())
    };
    check(oracle, 0, "oracle preflight checks")?;
    let check_costs = [
        check(pair[0], 0, "preflight checks")?,
        check(pair[1], index, "preflight checks")?,
    ];
    let sample_deadline = sampling_cutoff(deadline, &check_costs, &[true, true]);
    let mut fresh = [vec![Vec::new(); sizes.len()], vec![Vec::new(); sizes.len()]];
    let rounds = 2 + selection::maximum_samples(mode);
    let planned_rounds = 2 + if matches!(mode, Mode::Quick) { 3 } else { 28 };
    let mut previous_lap = Duration::ZERO;
    let mut schedule_counts = Vec::with_capacity(3 * sizes.len());
    for round in 0..rounds {
        if sample_deadline.saturating_duration_since(Instant::now()) <= previous_lap.mul_f64(1.4) {
            progress.budget_capped = true;
            break;
        }
        let lap_start = Instant::now();
        // Every pair sees identical seeds at the same round and size. Rank
        // pairs together only if their calibrated counts also match.
        let batch = 100_000 + round;
        for count in &mut progress.iterations {
            if let Some(workload) = workload_batch {
                *count = workload.iterations(*count);
            }
        }
        if round <= 2 {
            schedule_counts.extend_from_slice(&progress.iterations);
        }
        let points =
            confirmation_lap(
                sizes.len(),
                round,
                || Instant::now() < sample_deadline,
                |size_index| {
                    oracle
                        .request_typed(
                            json!({"op":"oracle","index":size_index,"batch":batch,
                            "count":progress.iterations[size_index]}),
                            deadline,
                        )
                        .map_err(|failure| {
                            (0, failure.with_context(|reason| format!(
                            "oracle, size index {size_index}, case batch:{batch}: {reason}"
                        )))
                        })
                },
                |size_index, which, expected, admit| {
                    let variant = [0, index][which];
                    let hashes = expected["hashes"]
                        .as_array()
                        .expect("validated oracle results");
                    let result = sample_batch_if(
                        pair[which],
                        size_index,
                        batch,
                        hashes,
                        deadline,
                        auxiliary.backend.native(),
                        admit,
                    );
                    if matches!(result, Ok(Some(_))) {
                        progress.checked[which] += hashes.len() as u64;
                    }
                    result.map_err(|failure| (variant, failure))
                },
            )?;
        let Some(points) = points else {
            progress.budget_capped = true;
            break;
        };
        for (size_index, [original, candidate]) in points.into_iter().enumerate() {
            if round >= 2 {
                fresh[0][size_index].push(original.body_us);
                fresh[1][size_index].push(candidate.body_us);
            } else {
                let size = sizes[size_index];
                let slowest_wall = original.work_wall_us.max(candidate.work_wall_us);
                let wall_cap = sample_deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    * 1e6
                    / ((planned_rounds - round) * sizes.len() * 3) as f64
                    * 0.6;
                let calibrated =
                    calibrate_iterations(original.body_us, slowest_wall, size, wall_cap);
                progress.iterations[size_index] = amortize_iterations(
                    calibrated,
                    MIN_FAST_SAMPLE_WORK_US,
                    original.body_us.min(candidate.body_us),
                    slowest_wall,
                    size,
                    wall_cap,
                );
            }
        }
        progress.calibrated |= round == 1;
        previous_lap = lap_start.elapsed();
        let size = *sizes.last().expect("at least one confirmation size");
        let baseline = fresh[0].last().unwrap();
        let candidate = fresh[1].last().unwrap();
        if baseline.len() >= selection::minimum_samples(mode)
            && summarize(size, baseline)
                .zip(summarize(size, candidate))
                .is_some_and(|(b, c)| selection::bounds_decided(&b, &c, thresholds, mode))
        {
            break;
        }
    }
    let original_check = check(pair[0], 0, "post-timing checks").map(|_| ());
    let candidate_failure = check(pair[1], index, "post-timing checks").err();
    retain_confirmation_failure(original_check, candidate_failure)?;
    let mut confirmation =
        crate::report::CacheConfirmation::measured(sizes, &fresh[0], &fresh[1], thresholds, mode);
    confirmation.set_common_batches(&fresh[1], &schedule_counts, mode);
    if progress.budget_capped && confirmation.samples < selection::minimum_samples(mode) {
        confirmation.reason = Some("budget reached".into());
    }
    Ok(confirmation)
}

struct MismatchDiagnostic {
    variant: usize,
    slot: usize,
    name: String,
}
impl MismatchDiagnostic {
    fn new(variant: usize, measurements: &Measurements, name: String) -> Self {
        Self {
            variant,
            slot: measurements.edge_cases_failed.len(),
            name,
        }
    }
    fn run(&self, auxiliary: &AuxiliaryWorkers<'_>, deadline: Instant) -> Result<String, String> {
        let tag = format!("diagnostic-{}-{}", self.variant, self.slot);
        let mut original = auxiliary
            .spawn(
                &auxiliary.root.join(format!("{tag}-original")),
                "diagnostic",
                None,
                0,
                deadline,
            )
            .map_err(ExecutionFailure::into_reason)?;
        let mut candidate = auxiliary
            .spawn(
                &auxiliary.root.join(format!("{tag}-candidate")),
                "diagnostic",
                None,
                self.variant,
                deadline,
            )
            .map_err(ExecutionFailure::into_reason)?;
        let detail = diagnose_workers(&mut original, &mut candidate, &self.name, deadline)?;
        original.finish()?;
        candidate.finish()?;
        Ok(detail)
    }
    fn record(self, report: &mut Report<'_>, detail: Result<String, String>) {
        let candidate = &mut report.candidates[self.variant - 1];
        let failure = &mut candidate.measurements.edge_cases_failed[self.slot];
        let detail = detail.unwrap_or_else(|e| format!("$: diagnostic unavailable ({e})"));
        if candidate.reason.as_deref() == Some(failure.as_str()) {
            candidate.reason = Some(format!("{failure}; diagnostic rerun: {detail}"));
        }
        *failure = format!("{failure}; diagnostic rerun: {detail}");
    }
}
fn diagnose_workers(
    b: &mut Worker,
    a: &mut Worker,
    name: &str,
    deadline: Instant,
) -> Result<String, String> {
    const MAX_INSPECT: u64 = 65_536;
    let bl = b.request(json!({"op":"diagnose","name":name}), deadline)?["length"]
        .as_u64()
        .ok_or("invalid diagnostic length")?;
    let al = a.request(json!({"op":"diagnose","name":name}), deadline)?["length"]
        .as_u64()
        .ok_or("invalid diagnostic length")?;
    let mut lo = 0;
    let mut hi = bl.max(al).min(MAX_INSPECT);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let req = json!({"op":"inspect","prefix":mid+1,"leaf":0});
        let bv = b.request(req.clone(), deadline)?;
        let av = a.request(req, deadline)?;
        if bv["hash"] == av["hash"] {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= bl.max(al) || lo == MAX_INSPECT {
        return Err("mismatch did not reproduce in the inspected prefix".to_owned());
    }
    let req = json!({"op":"inspect","prefix":0,"leaf":lo});
    let bv = b.request(req.clone(), deadline)?;
    let av = a.request(req, deadline)?;
    Ok(format!(
        "{}: {}",
        crate::diagnostics::bounded(name),
        crate::diagnostics::difference(
            (!bv["leaf"].is_null()).then_some(&bv["leaf"]),
            (!av["leaf"].is_null()).then_some(&av["leaf"])
        )
    ))
}
fn mismatch_preview(expected: &Value, actual: Option<&Value>) -> String {
    if let Some(e) = expected["detail"].as_array()
        && let Some(a) = actual.and_then(|v| v["detail"].as_array())
    {
        return format!(
            "{}: {}",
            expected["name"].as_str().unwrap_or("unknown"),
            crate::diagnostics::first(e, a)
        );
    }
    format!(
        "{}: expected={} actual={}",
        expected["name"].as_str().unwrap_or("unknown"),
        expected["preview"]
            .as_str()
            .unwrap_or("unavailable")
            .chars()
            .take(200)
            .collect::<String>(),
        actual
            .and_then(|v| v["preview"].as_str())
            .unwrap_or("missing result")
            .chars()
            .take(200)
            .collect::<String>()
    )
}

fn calibrate_iterations(us: f64, wall_per_call: f64, size: u64, wall_cap: f64) -> usize {
    let desired = (20_000.0 / us).ceil().max(1.0) as usize;
    let memory = (100_000 / size.max(1)).clamp(1, 65_536) as usize;
    let budget = (wall_cap / wall_per_call.max(0.001)).floor().max(1.0) as usize;
    desired.min(memory).min(budget).max(1)
}
const MIN_FAST_SAMPLE_WORK_US: f64 = 1_000.0;
fn target_work_us(mode: Mode) -> f64 {
    if matches!(mode, Mode::Quick) {
        2_000.0
    } else {
        20_000.0
    }
}
fn amortize_iterations(
    calibrated: usize,
    floor_work_us: f64,
    fastest_us: f64,
    slowest_wall: f64,
    size: u64,
    wall_cap: f64,
) -> usize {
    let minimum = (floor_work_us / fastest_us.max(0.001)).ceil().max(1.0) as usize;
    let memory = (100_000 / size.max(1)).clamp(1, 65_536) as usize;
    let budget = (wall_cap / slowest_wall.max(0.001)).floor().max(1.0) as usize;
    calibrated.max(minimum).min(memory).min(budget).max(1)
}
fn retain_complete_rounds(samples: &mut [Vec<Vec<f64>>], active: &[bool]) {
    let complete = samples
        .iter()
        .zip(active)
        .filter(|(_, a)| **a)
        .flat_map(|(s, _)| s.iter().map(Vec::len))
        .min()
        .unwrap_or(0);
    for variant in samples {
        for size in variant {
            size.truncate(complete);
        }
    }
}
pub(crate) fn native_wall_qualifies(
    original: &[Timing],
    candidate: &Evaluation,
    thresholds: crate::manifest::Thresholds,
    mode: Mode,
) -> bool {
    selection::select(original, std::slice::from_ref(candidate), thresholds, mode).winner
        == candidate.id
}

#[derive(Clone, Copy)]
struct BatchMeasurement {
    body_us: f64,
    // Full physical driver work remains the calibration/budget estimate.
    work_wall_us: f64,
    rpc_ns: u64,
    calls: usize,
    // Direct Rust monotonic intervals: guards, outcome hashing, GC/retained rehash.
    phases_ns: [u64; 3],
}
impl BatchMeasurement {
    fn phase_us(&self, phase: usize) -> f64 {
        self.phases_ns[phase] as f64 / 1000.0 / self.calls as f64
    }
    fn excess_trusted_phase_us(&self, upper: &[f64; 3]) -> f64 {
        (0..3)
            .map(|phase| (self.phase_us(phase) - upper[phase]).max(0.0))
            .sum()
    }
    fn parent_wall_us(&self, upper: &[f64; 3]) -> f64 {
        // The same original-distribution bound caps EVERY variant, including
        // the original. Positive-only paired differences would charge noise.
        // These intervals never use the adapter's body-clock value.
        let excluded: f64 = (0..3)
            .map(|phase| self.phase_us(phase).min(upper[phase]))
            .sum();
        self.rpc_ns as f64 / 1000.0 / self.calls as f64 - excluded
    }
}
fn native_phase_upper_bounds(original: &[BatchMeasurement]) -> Option<[f64; 3]> {
    if original.len() < 3 {
        return None;
    }
    let (rank, _) = selection::median_interval_parameters(original.len())?;
    let mut upper = [0.0; 3];
    for (phase, bound) in upper.iter_mut().enumerate() {
        let mut values: Vec<_> = original
            .iter()
            .map(|sample| sample.phase_us(phase))
            .collect();
        values.sort_by(f64::total_cmp);
        *bound = values[values.len() - rank - 1];
    }
    Some(upper)
}
fn refresh_native_parent_size(
    native: &[Vec<Vec<BatchMeasurement>>],
    parent: &mut [Vec<Vec<f64>>],
    size: usize,
) {
    let upper = native_phase_upper_bounds(&native[0][size]);
    for (actor, measured) in native.iter().enumerate() {
        parent[actor][size] = upper.map_or_else(Vec::new, |upper| {
            measured[size]
                .iter()
                .map(|sample| sample.parent_wall_us(&upper))
                .collect()
        });
    }
}
fn native_excess_median(samples: &[BatchMeasurement], upper: &[f64; 3]) -> f64 {
    native_median_cost(samples, |sample| sample.excess_trusted_phase_us(upper))
}
fn native_phase_excess_medians(samples: &[BatchMeasurement], upper: &[f64; 3]) -> [f64; 3] {
    std::array::from_fn(|phase| {
        native_median_cost(samples, |sample| {
            (sample.phase_us(phase) - upper[phase]).max(0.0)
        })
    })
}
fn native_median_cost(
    samples: &[BatchMeasurement],
    cost: impl Fn(&BatchMeasurement) -> f64,
) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut values: Vec<_> = samples.iter().map(cost).collect();
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}
fn trusted_phase_intervals(result: &Value, parent_ns: u64) -> Result<[u64; 3], String> {
    let phases: [u64; 3] = serde_json::from_value(result["phases_ns"].clone())
        .map_err(|_| "invalid trusted phase intervals".to_owned())?;
    let excluded = phases
        .iter()
        .try_fold(0u64, |sum, value| sum.checked_add(*value))
        .ok_or("trusted phase interval overflow")?;
    let worker_ns = result["total_ns"]
        .as_u64()
        .ok_or("missing worker wall interval")?;
    if excluded > worker_ns || worker_ns > parent_ns {
        return Err("trusted phase intervals exceed observed parent wall".to_owned());
    }
    Ok(phases)
}
fn sample_batch(
    worker: &mut Worker,
    index: usize,
    batch: usize,
    expected: &[Value],
    deadline: Instant,
    phased: bool,
) -> Result<BatchMeasurement, ExecutionFailure> {
    sample_batch_if(
        worker,
        index,
        batch,
        expected,
        deadline,
        phased,
        &mut || true,
    )
    .map(|point| point.expect("unconditional sample admission"))
}

fn sample_batch_if(
    worker: &mut Worker,
    index: usize,
    batch: usize,
    expected: &[Value],
    deadline: Instant,
    phased: bool,
    admit: &mut impl FnMut() -> bool,
) -> Result<Option<BatchMeasurement>, ExecutionFailure> {
    if !admit() {
        return Ok(None);
    }
    if expected.is_empty() {
        return Err("empty measured batch".into());
    }
    let work_start = Instant::now();
    worker.request_typed(
        json!({"op":"prepare","index":index,"batch":batch,"count":expected.len()}),
        deadline,
    )?;
    if !admit() {
        return Ok(None);
    }
    // One RPC covers the whole prepared batch, not one round trip per call.
    let parent_start = Instant::now();
    let request = if phased {
        json!({"op":"native_sample","index":index,"batch":batch,"count":expected.len()})
    } else {
        json!({"op":"sample","index":index,"batch":batch})
    };
    let timing = if phased {
        worker.request_typed(request, deadline)?
    } else {
        worker.request_checked(request, deadline, "hashes", expected)?
    };
    let rpc_ns = parent_start
        .elapsed()
        .as_nanos()
        .try_into()
        .map_err(|_| "parent interval overflow")?;
    let body_us = timing["us"]
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or("invalid sample body interval")?;
    let phases_ns = if phased {
        trusted_phase_intervals(&timing, rpc_ns)?
    } else {
        [0; 3]
    };
    // Native replies carry timing metadata only. Hash transfer/parsing is untimed.
    let result = if phased {
        worker.request_checked(
            json!({"op":"batch_result","count":expected.len()}),
            deadline,
            "hashes",
            expected,
        )?
    } else {
        timing
    };
    let hashes = result["hashes"]
        .as_array()
        .ok_or("missing measured outcomes")?;
    if hashes != expected {
        let call = hashes
            .iter()
            .zip(expected)
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        let mutation = if result["hashes"][call]["arguments"] != expected[call]["arguments"] {
            " (mutates its arguments differently)"
        } else {
            " (including aliasing)"
        };
        return Err(ExecutionFailure::Mismatch {
            reason: format!(
                "timed output/error/mock-call mismatch{mutation} at batch {batch}, size index {index}, call {call}"
            ),
            diagnostic: Some(format!("timed:{index}:{batch}:{call}")),
        });
    }
    let measured = BatchMeasurement {
        body_us,
        work_wall_us: work_start.elapsed().as_secs_f64() * 1e6 / expected.len() as f64,
        rpc_ns,
        calls: expected.len(),
        phases_ns,
    };
    Ok(Some(measured))
}

/// Reject overlap before creating a workdir or copying a repository. Resolve
/// existing symlink components, including symlink/.., without creating paths.
pub fn reject_repo_overlap(workdir: &Path, repo: &Path) -> Result<(), Error> {
    let Ok(repo) = fs::canonicalize(repo) else {
        return Ok(());
    };
    let absolute = if workdir.is_absolute() {
        workdir.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|e| Error::internal("cannot resolve workdir", e))?
            .join(workdir)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            c => {
                resolved.push(c.as_os_str());
                if let Ok(real) = fs::canonicalize(&resolved) {
                    resolved = real;
                }
            }
        }
    }
    if resolved.starts_with(&repo) || repo.starts_with(&resolved) {
        Err(Error::new(
            ExitCode::Usage,
            "--workdir must not overlap repo (including symlinks); with --repo, choose a caller-controlled directory outside the repo, not /tmp",
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone, serde::Serialize)]
pub struct Formatting {
    pub candidate: String,
    pub status: &'static str,
    pub input_hash: String,
    pub output_hash: Option<String>,
    pub reason: Option<String>,
}

fn format_candidates(
    parsed: &mut ParsedManifest,
    style: &mut Option<Result<StyleWorkspace, String>>,
    node: &Path,
    deadline: Instant,
) {
    parsed.formatting.clear();
    let Some(repo) = &parsed.manifest.repo else {
        return;
    };
    // Match the existing package-bin / self-contained Node script detection.
    let detected = repo.ancestors().any(|a| {
        a.join("node_modules/prettier/package.json").is_file()
            || a.join("node_modules/.bin/prettier").is_file()
    });
    if !detected {
        return;
    }
    for candidate in &mut parsed.manifest.candidates {
        let input_hash = crate::diagnostics::digest(&candidate.code);
        let result = match style {
            Some(Ok(style)) => style.format(&candidate.code, node, deadline),
            Some(Err(reason)) => Err(reason.clone()),
            None => Err("repository tooling unavailable".into()),
        };
        let (status, output_hash, reason) = match result {
            Ok(Some(code)) => {
                let hash = crate::diagnostics::digest(&code);
                candidate.code = code;
                ("formatted", Some(hash), None)
            }
            Ok(None) => (
                "skipped (ignored)",
                None,
                Some("skipped (ignored by repo); mandatory formatting not run".into()),
            ),
            Err(reason) => (
                "refused",
                None,
                Some(crate::diagnostics::bounded(&format!(
                    "failed: Prettier formatting: {reason}"
                ))),
            ),
        };
        parsed.formatting.push(Formatting {
            candidate: candidate.id.clone(),
            status,
            input_hash,
            output_hash,
            reason,
        });
    }
}

struct StyleTool {
    read_roots: Vec<PathBuf>,
    name: &'static str,
    executable: PathBuf,
    dependencies: PathBuf,
    package_root: PathBuf,
}
struct StyleWorkspace {
    repo: PathBuf,
    copy: PathBuf,
    candidate: PathBuf,
    original: String,
    fragment: Option<crate::code_file::Fragment>,
    tools: Vec<Result<StyleTool, String>>,
    baselines: Vec<Option<Result<Vec<String>, String>>>,
}
fn skipped_style(reason: &str) -> Vec<StyleCheck> {
    ["tsc", "eslint", "prettier"]
        .into_iter()
        .map(|tool| StyleCheck {
            tool: tool.to_owned(),
            status: format!("skipped: {reason}"),
        })
        .collect()
}
fn resolve_style_tool(repo: &Path, name: &'static str) -> Result<StyleTool, String> {
    let package = match name {
        "tsc" => "typescript",
        x => x,
    };
    for ancestor in repo.ancestors() {
        let dependencies = ancestor.join("node_modules");
        let package_dir = dependencies.join(package);
        let manifest = package_dir.join("package.json");
        if manifest.is_file() {
            let value: Value =
                serde_json::from_slice(&fs::read(&manifest).map_err(|e| e.to_string())?)
                    .map_err(|e| format!("invalid tool package.json: {e}"))?;
            let bin = value["bin"]
                .as_str()
                .or_else(|| value["bin"][name].as_str())
                .ok_or("tool package has no matching bin")?;
            let root = fs::canonicalize(package_dir).map_err(|e| e.to_string())?;
            let executable = fs::canonicalize(root.join(bin)).map_err(|e| e.to_string())?;
            if !executable.starts_with(&root) {
                return Err("tool bin escapes its package".to_owned());
            }
            let dependencies = fs::canonicalize(dependencies).map_err(|e| e.to_string())?;
            return Ok(StyleTool {
                read_roots: Vec::new(),
                name,
                executable,
                dependencies,
                package_root: root,
            });
        }
        // Self-contained Node script fallback, never execute pnpm shell shims.
        let bin = dependencies.join(".bin").join(name);
        if bin.is_file() {
            let executable = fs::canonicalize(bin).map_err(|e| e.to_string())?;
            let bytes = fs::read(&executable).map_err(|e| e.to_string())?;
            let source =
                std::str::from_utf8(&bytes).map_err(|_| "tool bin is not a Node script")?;
            if source.starts_with("#!") && !source.lines().next().unwrap_or("").contains("node") {
                continue;
            }
            return Ok(StyleTool {
                read_roots: Vec::new(),
                name,
                package_root: executable.parent().unwrap().to_owned(),
                executable,
                dependencies: fs::canonicalize(dependencies).map_err(|e| e.to_string())?,
            });
        }
    }
    Err("not installed or package bin unavailable (shell shims are not executed)".to_owned())
}
impl StyleWorkspace {
    fn prepare(
        repo: &Path,
        root: &Path,
        original: &str,
        language: &str,
        links: &crate::readonly_links::Links,
        fragment: Option<crate::code_file::Fragment>,
        deadline: Instant,
    ) -> Result<Self, String> {
        let repo = fs::canonicalize(repo).map_err(|e| e.to_string())?;
        let copy = root.join("style-repo");
        fs::create_dir(&copy).map_err(|e| e.to_string())?;
        copy_tree(&repo, &copy, &repo, links, &mut (0, 0), deadline).map_err(|e| e.to_string())?;
        links.install(&copy).map_err(|e| e.to_string())?;
        if !links.contains(Path::new("node_modules")) {
            link_style_dependencies(&repo, &copy, deadline)?;
        }
        let snippet = fragment.as_ref().map_or(original, |f| f.source.as_str());
        // Preserve the original's module context and path/globs when locatable.
        let mut files = Vec::new();
        style_sources(&copy, &mut files).map_err(|e| e.to_string())?;
        files.sort();
        let mut found = None;
        for file in files {
            let text = fs::read_to_string(&file).map_err(|e| e.to_string())?;
            if text.contains(snippet) {
                found = Some((file, text));
                break;
            }
        }
        let (candidate, original) = if let Some(found) = found {
            found
        } else {
            let extension = if language == "ts" || copy.join("tsconfig.json").is_file() {
                "ts"
            } else {
                "js"
            };
            let parent = copy.join("src");
            fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
            (
                parent.join(format!("snail-candidate.{extension}")),
                original.to_owned(),
            )
        };
        let mut tools: Vec<_> = ["tsc", "eslint", "prettier"]
            .into_iter()
            .map(|name| resolve_style_tool(&repo, name))
            .collect();
        for tool in tools.iter_mut().filter_map(|t| t.as_mut().ok()) {
            tool.read_roots = links.targets().cloned().collect();
        }
        Ok(Self {
            repo,
            copy,
            candidate,
            original,
            fragment,
            tools,
            baselines: vec![None, None, None],
        })
    }
    fn format(
        &mut self,
        code: &str,
        node: &Path,
        deadline: Instant,
    ) -> Result<Option<String>, String> {
        let tool = self.tools[2].as_ref().map_err(Clone::clone)?;
        style_write(&self.copy, &self.candidate, code.as_bytes())?;
        let info = run_style_command(
            tool,
            &self.repo,
            &self.copy,
            &self.candidate,
            node,
            deadline,
            StyleOperation::FileInfo,
        )?;
        if info.status != Some(0) {
            return Err(formatter_failure(&info, &self.repo, &self.copy));
        }
        let info: Value = serde_json::from_str(&info.stdout)
            .map_err(|_| "unsupported config inheritance: Prettier file-info unavailable")?;
        match info["ignored"].as_bool() {
            Some(true) => return Ok(None),
            Some(false) => (),
            None => {
                return Err(
                    "unsupported config inheritance: missing Prettier ignore result".into(),
                );
            }
        }
        let output = run_style_command(
            tool,
            &self.repo,
            &self.copy,
            &self.candidate,
            node,
            deadline,
            StyleOperation::Format,
        )?;
        if output.status != Some(0) {
            return Err(formatter_failure(&output, &self.repo, &self.copy));
        }
        if output.stdout.len() > 256 * 1024 || output.stdout.trim().is_empty() {
            return Err("formatter output is not bounded nonempty UTF-8".into());
        }
        style_write(&self.copy, &self.candidate, output.stdout.as_bytes())?;
        Ok(Some(output.stdout))
    }
    fn checks(
        &mut self,
        original_snippet: &str,
        code: &str,
        node: &Path,
        deadline: Instant,
    ) -> Vec<StyleCheck> {
        let mut checks = Vec::new();
        for i in 0..self.tools.len() {
            let name = ["tsc", "eslint", "prettier"][i];
            let status = match &self.tools[i] {
                Err(reason) => format!("skipped: {reason}"),
                Ok(tool) => {
                    if self.baselines[i].is_none() {
                        self.baselines[i] = Some(
                            style_write(&self.copy, &self.candidate, self.original.as_bytes())
                                .map_err(|e| e.to_string())
                                .and_then(|()| {
                                    run_style(
                                        tool,
                                        &self.repo,
                                        &self.copy,
                                        &self.candidate,
                                        node,
                                        deadline,
                                    )
                                }),
                        );
                    }
                    match self.baselines[i].as_ref().unwrap() {
                        Err(reason) => format!("skipped: baseline tool infrastructure: {reason}"),
                        Ok(baseline) => {
                            let rewritten = if let Some(fragment) = &self.fragment {
                                match fragment.replacement(code) {
                                    Ok(replacement) => {
                                        self.original.replacen(&fragment.source, &replacement, 1)
                                    }
                                    Err(_) => {
                                        checks.push(StyleCheck { tool: name.to_owned(), status: "failed: candidate does not preserve source declaration context".into() });
                                        continue;
                                    }
                                }
                            } else {
                                self.original.replacen(original_snippet, code, 1)
                            };
                            match style_write(&self.copy, &self.candidate, rewritten.as_bytes())
                                .map_err(|e| e.to_string())
                                .and_then(|()| {
                                    run_style(
                                        tool,
                                        &self.repo,
                                        &self.copy,
                                        &self.candidate,
                                        node,
                                        deadline,
                                    )
                                }) {
                                Err(reason) => format!("skipped: tool infrastructure: {reason}"),
                                Ok(actual) => {
                                    let mut remaining = baseline.clone();
                                    let mut added = Vec::new();
                                    for message in actual {
                                        if let Some(at) =
                                            remaining.iter().position(|m| m == &message)
                                        {
                                            remaining.remove(at);
                                        } else {
                                            added.push(message);
                                        }
                                    }
                                    if added.is_empty() {
                                        "passed".to_owned()
                                    } else {
                                        format!(
                                            "failed: {} new diagnostics: {}",
                                            added.len(),
                                            added.join("; ").chars().take(500).collect::<String>()
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            };
            checks.push(StyleCheck {
                tool: name.to_owned(),
                status,
            });
        }
        checks
    }
}
fn dependency_roots(repo: &Path) -> Vec<PathBuf> {
    repo.ancestors()
        .filter_map(|p| fs::canonicalize(p.join("node_modules")).ok())
        .collect()
}
fn link_style_dependencies(repo: &Path, copy: &Path, deadline: Instant) -> Result<(), String> {
    let destination = copy.join("node_modules");
    if fs::symlink_metadata(&destination).is_ok() {
        fs::remove_file(&destination).map_err(|e| e.to_string())?;
    }
    let mut count = 0;
    for root in dependency_roots(repo) {
        fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let pairs = if name.to_string_lossy().starts_with('@') {
                let target = destination.join(&name);
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                fs::read_dir(entry.path())
                    .map_err(|e| e.to_string())?
                    .map(|e| e.map(|e| (e.path(), target.join(e.file_name()))))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?
            } else {
                vec![(entry.path(), destination.join(name))]
            };
            for (source, target) in pairs {
                count += 1;
                if count > 5000 || Instant::now() >= deadline {
                    return Err("dependency linking limit/budget exceeded".to_owned());
                }
                if fs::symlink_metadata(&target).is_err() {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(
                        fs::canonicalize(source).map_err(|e| e.to_string())?,
                        target,
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
    }
    Ok(())
}
fn style_sources(path: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() || entry.file_name() == "node_modules" {
            continue;
        }
        if kind.is_dir() {
            style_sources(&entry.path(), files)?;
        } else if entry
            .path()
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| ["js", "ts", "mjs", "cjs", "tsx", "jsx"].contains(&s))
        {
            files.push(entry.path());
        }
    }
    Ok(())
}
// Even a caller-trusted tool may leave hostile symlinks. Never let the Rust
// parent follow a rewritten copy path into the original repository or host.
fn style_file(copy: &Path, path: &Path) -> Result<fs::File, String> {
    if fs::canonicalize(copy).map_err(|e| e.to_string())? != copy
        || !fs::canonicalize(path.parent().ok_or("missing style parent")?)
            .map_err(|e| e.to_string())?
            .starts_with(copy)
    {
        return Err("style copy path escaped through symlink".to_owned());
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())
}
fn style_write(copy: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    style_file(copy, path)?
        .write_all(bytes)
        .map_err(|e| e.to_string())
}

fn run_style(
    tool: &StyleTool,
    repo: &Path,
    copy: &Path,
    candidate: &Path,
    node: &Path,
    deadline: Instant,
) -> Result<Vec<String>, String> {
    let output = run_style_command(
        tool,
        repo,
        copy,
        candidate,
        node,
        deadline,
        StyleOperation::Check,
    )?;
    diagnostics(
        tool.name,
        output.status,
        &format!("{}\n{}", output.stdout, output.stderr),
    )
}

#[derive(Clone, Copy, PartialEq)]
enum StyleOperation {
    Check,
    Format,
    FileInfo,
}
struct StyleOutput {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

// Resolve only known ancestor config files, never grant ancestor directory
// data access. Relative imports outside those capabilities fail closed.
fn prettier_config_reads(repo: &Path) -> Result<Vec<PathBuf>, String> {
    const NAMES: &[&str] = &[
        "package.json",
        ".editorconfig",
        ".prettierrc",
        ".prettierrc.json",
        ".prettierrc.yml",
        ".prettierrc.yaml",
        ".prettierrc.json5",
        ".prettierrc.toml",
        ".prettierrc.js",
        ".prettierrc.ts",
        ".prettierrc.mjs",
        ".prettierrc.mts",
        ".prettierrc.cjs",
        ".prettierrc.cts",
        "prettier.config.js",
        "prettier.config.ts",
        "prettier.config.mjs",
        "prettier.config.mts",
        "prettier.config.cjs",
        "prettier.config.cts",
    ];
    let paths = repo
        .ancestors()
        .flat_map(|p| NAMES.iter().map(move |name| p.join(name)))
        .collect::<Vec<_>>();
    if paths.iter().any(|p| p.is_dir()) {
        return Err("unsupported config inheritance: configuration is not a regular file".into());
    }
    Ok(paths)
}
fn run_style_command(
    tool: &StyleTool,
    repo: &Path,
    copy: &Path,
    candidate: &Path,
    node: &Path,
    deadline: Instant,
    operation: StyleOperation,
) -> Result<StyleOutput, String> {
    if Instant::now() >= deadline {
        return Err("wall-clock budget exhausted".into());
    }
    let prettier = tool.name == "prettier";
    let real_file = repo.join(candidate.strip_prefix(copy).map_err(|e| e.to_string())?);
    let policy_path = copy.join(format!(".snail-{}.sb", tool.name));
    let mut reads = dependency_roots(repo);
    reads.extend(tool.read_roots.iter().cloned());
    reads.extend([
        repo.to_owned(),
        copy.to_owned(),
        tool.dependencies.clone(),
        tool.package_root.clone(),
        tool.executable.clone(),
    ]);
    let directory_reads = reads
        .iter()
        .filter(|p| p.is_dir())
        .cloned()
        .collect::<Vec<_>>();
    if prettier {
        reads.extend(prettier_config_reads(repo)?);
    }
    reads.sort();
    reads.dedup();
    let borrowed = reads.iter().map(PathBuf::as_path).collect::<Vec<_>>();
    let mut policy = profile(node, &borrowed, Some(copy));
    for root in directory_reads {
        policy.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            json!(root.to_string_lossy())
        ));
    }
    style_write(copy, &policy_path, policy.as_bytes())?;
    // Prettier's ignore paths are relative to its real repository cwd. Only the
    // scratch copy is writable; the real file is supplied as context, not input.
    let mut c = command(node, &policy_path, if prettier { repo } else { copy });
    c.env("HOME", copy).env("TMPDIR", copy);
    for path in &reads {
        c.arg(format!("--allow-fs-read={}", path.display()));
    }
    c.arg(format!("--allow-fs-write={}", copy.display()))
        .arg(&tool.executable);
    match tool.name {
        "tsc" => {
            let config = copy.join(".snail-tsconfig.json");
            let relative = candidate.strip_prefix(copy).map_err(|e| e.to_string())?;
            let mut value = json!({"compilerOptions":{"noEmit":true},"files":[relative],"include":[],"exclude":[]});
            if copy.join("tsconfig.json").is_file() {
                value["extends"] = json!("./tsconfig.json");
            }
            if candidate
                .extension()
                .is_some_and(|e| ["js", "cjs", "mjs"].contains(&e.to_string_lossy().as_ref()))
            {
                value["compilerOptions"]["allowJs"] = json!(true);
                value["compilerOptions"]["checkJs"] = json!(true);
            }
            style_write(
                copy,
                &config,
                &serde_json::to_vec(&value).map_err(|e| e.to_string())?,
            )?;
            c.args(["--noEmit", "--pretty", "false", "--project"])
                .arg(config);
        }
        "eslint" => {
            c.args(["--max-warnings", "0", "--no-ignore", "--format", "json"])
                .arg(candidate);
        }
        _ => {
            if operation == StyleOperation::FileInfo {
                c.arg("--file-info").arg(&real_file);
            } else {
                if operation == StyleOperation::Check {
                    c.arg("--check");
                }
                c.arg("--stdin-filepath").arg(&real_file);
            }
        }
    }
    let mut output = style_file(copy, &copy.join(format!(".snail-{}.out", tool.name)))?;
    let mut errors = style_file(copy, &copy.join(format!(".snail-{}.err", tool.name)))?;
    c.stdout(output.try_clone().map_err(|e| e.to_string())?)
        .stderr(errors.try_clone().map_err(|e| e.to_string())?);
    if prettier && operation != StyleOperation::FileInfo {
        c.stdin(fs::File::open(candidate).map_err(|e| e.to_string())?);
    } else {
        c.stdin(Stdio::null());
    }
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let end = deadline.min(Instant::now() + Duration::from_secs(10));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(e) => {
                let _ = group_signal(&child, 9);
                let _ = child.wait();
                return Err(e.to_string());
            }
            _ if Instant::now() >= end => {
                let _ = group_signal(&child, 9);
                let _ = child.wait();
                return Err("timeout (10 s or remaining global budget)".into());
            }
            _ => thread::park_timeout(Duration::from_millis(5)),
        }
        if output.metadata().map_or(0, |m| m.len()) + errors.metadata().map_or(0, |m| m.len())
            > 1024 * 1024
        {
            let _ = group_signal(&child, 9);
            let _ = child.wait();
            return Err("diagnostic output exceeds 1 MiB".into());
        }
    };
    let read = |file: &mut fs::File| -> Result<String, String> {
        file.rewind().map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 1024 * 1024 {
            return Err("diagnostic output exceeds 1 MiB".into());
        }
        String::from_utf8(bytes).map_err(|_| "tool output is not UTF-8".into())
    };
    let stdout = read(&mut output)?;
    let stderr = read(&mut errors)?;
    if stdout.len() + stderr.len() > 1024 * 1024 {
        return Err("diagnostic output exceeds 1 MiB".into());
    }
    Ok(StyleOutput {
        status: status.code(),
        stdout,
        stderr,
    })
}

fn formatter_failure(output: &StyleOutput, repo: &Path, copy: &Path) -> String {
    let line = output
        .stderr
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no stderr");
    let mut clean = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if !c.is_control() {
            clean.push(c);
        }
    }
    let mut sanitized = String::new();
    let mut chars = clean.char_indices().peekable();
    let mut previous = None;
    while let Some((index, c)) = chars.next() {
        let token_start = previous.is_none_or(|p: char| p.is_whitespace() || "'\"(:=[".contains(p));
        let rest = &clean[index..];
        let absolute = (c == '/' || c == '\\') && token_start;
        let windows = c.is_ascii_alphabetic() && {
            let mut look = chars.clone();
            look.next().is_some_and(|(_, c)| c == ':')
                && look.next().is_some_and(|(_, c)| c == '/' || c == '\\')
        };
        let parent = rest.starts_with("./")
            || rest.starts_with("../")
            || rest.starts_with("..\\")
            || rest.starts_with("~/");
        if absolute || windows || parent {
            let known = [(repo, "<repo>"), (copy, "<workdir>")]
                .into_iter()
                .find(|(p, _)| {
                    let p = p.to_string_lossy();
                    rest.strip_prefix(p.as_ref())
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                });
            if let Some((path, label)) = known {
                sanitized.push_str(label);
                let end = index + path.to_string_lossy().len();
                while chars.peek().is_some_and(|(i, _)| *i < end) {
                    chars.next();
                }
                previous = Some('>');
                continue;
            }
            sanitized.push_str("<path>");
            let quote = previous.filter(|c| *c == '\'' || *c == '"');
            while chars.peek().is_some_and(|(_, c)| {
                if let Some(q) = quote {
                    *c != q
                } else {
                    !c.is_whitespace() && !"'\")],".contains(*c)
                }
            }) {
                chars.next();
            }
        } else {
            sanitized.push(c);
        }
        previous = Some(c);
    }
    // Node may mask a denied module-resolution stat as MODULE_NOT_FOUND.
    let missing_module = [
        "Cannot find module",
        "Cannot find package",
        "MODULE_NOT_FOUND",
    ]
    .iter()
    .any(|s| output.stderr.contains(s));
    let inherited_missing = missing_module
        && prettier_config_reads(repo)
            .unwrap_or_default()
            .iter()
            .any(|p| p.parent() != Some(repo) && p.is_file());
    let inheritance = if inherited_missing
        || ["ERR_ACCESS_DENIED", "EACCES", "EPERM"]
            .iter()
            .any(|s| output.stderr.contains(s))
    {
        "unsupported config inheritance; "
    } else {
        ""
    };
    let exit = output
        .status
        .map_or_else(|| "signal".into(), |n| n.to_string());
    format!("{inheritance}formatter exit {exit}: {sanitized}")
        .chars()
        .take(260)
        .collect()
}
fn diagnostics(tool: &str, exit: Option<i32>, text: &str) -> Result<Vec<String>, String> {
    if exit.is_none() || exit.is_some_and(|n| n > 2) {
        return Err(format!("tool exited abnormally: {exit:?}"));
    }
    if tool == "eslint" {
        let values: Value =
            serde_json::from_str(text).map_err(|_| "eslint JSON diagnostics unavailable")?;
        let files = values.as_array().ok_or("eslint JSON diagnostics invalid")?;
        let mut result = Vec::new();
        for file in files {
            for message in file["messages"]
                .as_array()
                .ok_or("eslint messages unavailable")?
            {
                if message["ruleId"].is_null()
                    && message["message"].as_str().is_some_and(|s| {
                        s.starts_with("File ignored") || s.contains("no matching configuration")
                    })
                {
                    return Err("eslint file/config unavailable".to_owned());
                }
                result.push(format!(
                    "{}:{}:{}",
                    message["ruleId"], message["severity"], message["message"]
                ));
            }
        }
        return Ok(result);
    }
    if tool == "prettier" {
        return if exit == Some(0) {
            Ok(vec![])
        } else if exit == Some(1) {
            Ok(vec!["prettier: file is not formatted".to_owned()])
        } else {
            Err("prettier infrastructure failure".to_owned())
        };
    }
    let mut result = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(at) = line.find("error TS") {
            let message = &line[at..];
            if [
                "error TS5083:",
                "error TS5058:",
                "error TS18003:",
                "error TS18002:",
            ]
            .iter()
            .any(|prefix| message.starts_with(prefix))
            {
                return Err("tsc project/config unavailable".to_owned());
            }
            result.push(message.to_owned());
        } else if ["at ", "node:", "Error:", "Error [", "SyntaxError:"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            return Err("tsc runtime unavailable".to_owned());
        } else {
            result.push(line.to_owned());
        }
    }
    if exit != Some(0) && result.is_empty() {
        return Err("tool failed without diagnostics".to_owned());
    }
    Ok(result)
}

fn copy_tree(
    from: &Path,
    to: &Path,
    repo: &Path,
    links: &crate::readonly_links::Links,
    budget: &mut (usize, u64),
    deadline: Instant,
) -> Result<(), Error> {
    for entry in fs::read_dir(from).map_err(|e| Error::internal("cannot read repo", e))? {
        if Instant::now() >= deadline {
            return Err(Error::invalid("repo style copy exceeded wall-clock budget"));
        }
        let entry = entry.map_err(|e| Error::internal("cannot read repo entry", e))?;
        if links.contains(entry.path().strip_prefix(repo).unwrap()) {
            continue;
        }
        if [".git", "node_modules", "target", ".next", "dist"]
            .iter()
            .any(|n| entry.file_name() == *n)
        {
            continue;
        }
        let meta = entry
            .file_type()
            .map_err(|e| Error::internal("cannot inspect repo entry", e))?;
        if meta.is_symlink() {
            continue;
        } // Never follow a copy outside the repo.
        let destination = to.join(entry.file_name());
        budget.0 += 1;
        if budget.0 > 10000 {
            return Err(Error::invalid("repo style copy exceeds 10000 entries"));
        }
        if meta.is_dir() {
            fs::create_dir(&destination)
                .map_err(|e| Error::internal("cannot copy repo directory", e))?;
            copy_tree(&entry.path(), &destination, repo, links, budget, deadline)?;
        } else if meta.is_file() {
            budget.1 += entry
                .metadata()
                .map_err(|e| Error::internal("cannot inspect repo file", e))?
                .len();
            if budget.1 > 32 * 1024 * 1024 {
                return Err(Error::invalid("repo style copy exceeds 32 MiB"));
            }
            fs::copy(entry.path(), destination)
                .map_err(|e| Error::internal("cannot copy repo file", e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    fn shell_worker_command(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command
    }
    fn shell_worker(script: &str, cap: Duration) -> Worker {
        let mut worker = Worker::spawn(shell_worker_command(script)).unwrap();
        worker.request_cap = cap;
        worker
    }
    fn kind(worker: &Worker) -> u8 {
        worker.timeout_kind.load(Ordering::SeqCst)
    }

    #[test]
    fn only_a_wait_ending_at_the_request_cap_is_a_request_timeout() {
        let budget = || Instant::now() + Duration::from_secs(10);
        let mut worker = shell_worker("sleep 10", Duration::from_millis(50));
        let error = worker.receive(budget()).unwrap_err();
        assert_eq!(
            error,
            "sandbox worker wall-clock timeout (50 ms request timeout)"
        );
        assert_eq!(kind(&worker), TIMEOUT_REQUEST);
        // The shared deadline ending the wait is a budget stop, not a timeout.
        let mut worker = shell_worker("sleep 10", Duration::from_secs(10));
        let error = worker
            .receive(Instant::now() + Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(
            error,
            "sandbox worker wall-clock timeout (evaluation budget)"
        );
        assert_eq!(kind(&worker), TIMEOUT_NONE);
        // A closed reply stream (exit, protocol error, flood) is never a timeout.
        let mut worker = shell_worker("exit 0", Duration::from_secs(10));
        assert!(worker.child.wait().unwrap().success());
        assert_eq!(worker.receive(budget()).unwrap_err(), EXITED_UNEXPECTEDLY);
        let error = worker.receive(budget()).unwrap_err();
        assert_eq!(
            error, EXITED_UNEXPECTEDLY,
            "Disconnected after the reader stopped"
        );
        assert_eq!(kind(&worker), TIMEOUT_NONE);
    }

    #[test]
    #[cfg(unix)]
    fn deadline_cleanup_keeps_a_failed_stop_and_late_worker_errors() {
        let request = json!({"op":"check","nonce":"test-nonce"});
        // No reply can race the zero-duration receive: the child is waiting
        // for a phase marker. Release it only after the actual wait expires.
        for (reply, expected) in [
            ("", EXITED_UNEXPECTEDLY),
            ("not-json", "invalid worker protocol"),
            (
                r#"{"op":"check","nonce":"test-nonce","violation":null,"unresolved_name":false,"error":"check failed"}"#,
                "check failed",
            ),
        ] {
            let mut worker = shell_worker(
                &format!(
                    "read -r phase && printf '%s' '{reply}' && if [ -n '{reply}' ]; then printf '\\n'; fi"
                ),
                Duration::from_secs(10),
            );
            *worker.pending_nonce.lock().unwrap() = Some("test-nonce".into());
            let expired = worker.wait_for_reply(Instant::now());
            assert!(matches!(
                expired,
                Err(ReplyFailure::WaitExpired {
                    request_cap: false,
                    ..
                })
            ));
            worker.input.write_all(b"postcheck\n").unwrap();
            assert!(worker.child.wait().unwrap().success());
            let stopped = group_signal(&worker.child, libc::SIGSTOP);
            assert!(stopped.is_err());
            let failure = worker
                .complete_reply(expired, Some(&request), stopped)
                .unwrap_err();
            assert!(matches!(failure, ExecutionFailure::Error(_)));
            assert_eq!(failure.into_reason(), expected);
        }
        // A reader can observe an independent stream failure even when the
        // child is alive and SIGSTOP succeeds.
        let mut worker = shell_worker(
            "read -r phase; exec 1>&-; read -r stay_alive",
            Duration::from_secs(10),
        );
        let expired = worker.wait_for_reply(Instant::now());
        worker.input.write_all(b"postcheck\n").unwrap();
        assert_eq!(
            worker
                .responses
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err(),
            EXITED_UNEXPECTEDLY
        );
        let stopped = group_signal(&worker.child, libc::SIGSTOP);
        assert!(stopped.is_ok());
        let failure = worker
            .complete_reply(expired, Some(&request), stopped)
            .unwrap_err();
        assert!(matches!(failure, ExecutionFailure::Error(_)));
        assert_eq!(failure.into_reason(), "sandbox worker reply stream closed");
        let mut worker = shell_worker("read -r phase", Duration::from_secs(10));
        let expired = worker.wait_for_reply(Instant::now());
        let failure = worker
            .complete_reply(expired, Some(&request), Err("could not stop worker".into()))
            .unwrap_err();
        assert!(matches!(failure, ExecutionFailure::Error(_)));
        assert_eq!(failure.into_reason(), "could not stop worker");
    }

    #[test]
    #[cfg(unix)]
    fn parent_termination_ignores_only_the_truncated_frame() {
        for (ending, error) in [
            ("", None),
            ("; printf '\\n'", Some("invalid worker protocol")),
        ] {
            let mut command = shell_worker_command(&format!(
                "printf '{{' {ending}; printf 'written\\n' >&2; read -r phase"
            ));
            command.stderr(Stdio::piped());
            let mut worker = Worker::spawn(command).unwrap();
            // A marker on a separate pipe proves the bytes were written before
            // parent termination, without depending on reader scheduling.
            let mut marker = String::new();
            BufReader::new(worker.child.stderr.take().unwrap())
                .read_line(&mut marker)
                .unwrap();
            assert_eq!(marker, "written\n");
            if let Some(error) = error {
                assert_eq!(worker.finish().unwrap_err(), error);
            } else {
                let failure = worker.receive_typed(Instant::now()).unwrap_err();
                assert!(matches!(failure, ExecutionFailure::Budget(_)));
                worker.finish().unwrap();
            }
        }
        let mut worker = shell_worker("printf '{'", Duration::from_secs(10));
        assert_eq!(
            worker
                .receive(Instant::now() + Duration::from_secs(5))
                .unwrap_err(),
            "invalid worker protocol: incomplete frame"
        );
    }

    #[test]
    #[cfg(unix)]
    fn deadline_drain_checks_late_results_but_never_accepts_success() {
        for mismatch in [false, true] {
            let mut command = shell_worker_command(
                "read -r phase; printf '%s\\n' '{\"op\":\"check\",\"nonce\":\"test-nonce\",\"checks\":[],\"input_types\":[],\"scaling\":{},\"violation\":null,\"unresolved_name\":false}'; printf 'written\\n' >&2; read -r phase",
            );
            command.stderr(Stdio::piped());
            let mut worker = Worker::spawn(command).unwrap();
            *worker.pending_nonce.lock().unwrap() = Some("test-nonce".into());
            let baseline = if mismatch {
                vec![json!({"name":"baseline"})]
            } else {
                vec![]
            };
            let expired = worker.wait_for_reply(Instant::now());
            worker.input.write_all(b"go\n").unwrap();
            let mut marker = String::new();
            BufReader::new(worker.child.stderr.take().unwrap())
                .read_line(&mut marker)
                .unwrap();
            assert_eq!(marker, "written\n");
            let stopped = group_signal(&worker.child, libc::SIGSTOP);
            let failure = worker
                .complete_reply_checked(
                    expired,
                    Some(&json!({"op":"check","nonce":"test-nonce"})),
                    stopped,
                    Some(("checks", &baseline)),
                )
                .unwrap_err();
            if mismatch {
                assert!(matches!(failure, ExecutionFailure::Mismatch { .. }));
            } else {
                assert!(matches!(failure, ExecutionFailure::Budget(_)));
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn unsolicited_partial_frame_after_startup_is_not_excused() {
        let mut command = shell_worker_command(
            "printf '{\"ready\":true}\\n{'; printf 'written\\n' >&2; read -r phase",
        );
        command.stderr(Stdio::piped());
        let mut worker = Worker::spawn(command).unwrap();
        assert_eq!(
            worker
                .receive(Instant::now() + Duration::from_secs(5))
                .unwrap()["ready"],
            true
        );
        let mut marker = String::new();
        BufReader::new(worker.child.stderr.take().unwrap())
            .read_line(&mut marker)
            .unwrap();
        assert_eq!(marker, "written\n");
        assert_eq!(
            worker.finish().unwrap_err(),
            "invalid worker protocol: incomplete frame"
        );
    }

    #[test]
    fn a_cpu_time_limit_kill_is_named_and_flagged() {
        // Real RLIMIT_CPU: the shell spins until the kernel sends SIGXCPU.
        let mut worker = shell_worker("ulimit -t 1; while :; do :; done", Duration::from_secs(10));
        let error = worker
            .receive(Instant::now() + Duration::from_secs(10))
            .unwrap_err();
        assert_eq!(
            error,
            "sandbox worker killed by its CPU-time limit (SIGXCPU)"
        );
        assert_eq!(kind(&worker), TIMEOUT_CPU);
    }

    fn parsed(limits: Option<Value>) -> ParsedManifest {
        let mut manifest = json!({"version":1,"language":"js","original":{"entry":"f","code":"function f(x){return x;}"},"candidates":[],"inputs":{"cases":[],"types":[{"type":"array","items":{"type":"number"}}]}});
        if let Some(limits) = limits {
            manifest["limits"] = limits;
        }
        crate::manifest::parse(&serde_json::to_vec(&manifest).unwrap()).unwrap()
    }

    #[test]
    fn guidance_explains_that_one_request_is_a_whole_pass() {
        let parsed = parsed(Some(json!({"request_timeout_ms":20000})));
        let failure = "edge checks, variant original: size index n/a, case UTC:edge:24: sandbox worker wall-clock timeout (20000 ms request timeout)";
        let decision = baseline_timeout(&parsed, Mode::Precise, failure, TIMEOUT_REQUEST);
        assert_eq!(decision.reason, BASELINE_TIMEOUT);
        let guidance = decision.guidance.unwrap();
        for part in [
            "longer than the 20000 ms per-request timeout (limits.request_timeout_ms)",
            "case UTC:edge:24",
            "One request is a whole correctness pass or timed batch, not one call",
            "at least 99 calls), so each call gets roughly 202 ms",
            "Reducing the input (inputs.generated_sizes, explicit case or workload sizes) is usually the first fix",
            "otherwise raise limits.request_timeout_ms (1000..=60000)",
        ] {
            assert!(guidance.contains(part), "{part}: {guidance}");
        }
        assert!(!guidance.contains("--mode precise"), "{guidance}");
        let batch = "timing, variant original, size index 2, case batch:3: sandbox worker wall-clock timeout (2000 ms request timeout)";
        let guidance = baseline_timeout(&self::parsed(None), Mode::Quick, batch, TIMEOUT_REQUEST)
            .guidance
            .unwrap();
        assert!(guidance.contains("(quick-mode default)"), "{guidance}");
        assert!(
            guidance.contains("one timed batch runs the calibrated calls"),
            "{guidance}"
        );
        assert!(guidance.contains("use --mode precise"), "{guidance}");
        let guidance = baseline_timeout(&parsed, Mode::Precise, failure, TIMEOUT_CPU)
            .guidance
            .unwrap();
        assert!(
            guidance.contains("used up its 60 s CPU-time limit (the shared evaluation budget; limits.request_timeout_ms cannot raise it)"),
            "{guidance}"
        );
        assert!(guidance.contains("is usually the first fix"), "{guidance}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn primary_postcheck_budget_is_incomplete_not_a_failed_edge_case() {
        let parsed = crate::manifest::parse(
            br#"{
                "version":1,"language":"js",
                "original":{"entry":"f","code":"function f(x){return x;}"},
                "candidates":[{"id":"copy","code":"function f(x){return x;}","source":"agent"}],
                "inputs":{"cases":[{"args":[1]}],"types":[{"type":"number"}]}
            }"#,
        )
        .unwrap();
        let mut report = Report::step1(&parsed, Mode::Quick);
        assert!(record_primary_postcheck_failure(
            &mut report,
            0,
            ExecutionFailure::Budget("evaluation wall-clock budget exhausted".into()),
        ));
        assert!(!original_timing_eligible(&report));
        assert!(report.original_measurements.edge_cases_failed.is_empty());
        assert!(
            report
                .original_measurements
                .sampling_status
                .as_deref()
                .unwrap()
                .contains("budget")
        );

        report.candidates[0].status = "passed";
        let location = "size index 2, case size:100000";
        assert!(record_primary_postcheck_failure(
            &mut report,
            1,
            ExecutionFailure::Budget(format!(
                "{location}: sandbox worker wall-clock timeout (evaluation budget)"
            )),
        ));
        let candidate = &report.candidates[0];
        assert_eq!(candidate.status, "not evaluated");
        assert!(candidate.measurements.edge_cases_failed.is_empty());
        assert!(!candidate.measurements.post_timing_checks_passed);
        assert!(candidate.reason.as_deref().unwrap().contains(location));

        for error in [
            "sandbox worker wall-clock timeout (2000 ms request timeout)",
            "output/error/mock-call mismatch",
        ] {
            let mut report = Report::step1(&parsed, Mode::Quick);
            assert!(!record_primary_postcheck_failure(
                &mut report,
                1,
                ExecutionFailure::Error(format!("{location}: {error}")),
            ));
            let candidate = &report.candidates[0];
            assert_eq!(candidate.status, "failed");
            assert_eq!(
                candidate.measurements.edge_cases_failed,
                [format!(
                    "post-timing checks, variant copy: {location}: {error}"
                )]
            );
        }
    }

    #[test]
    fn confirmation_original_failures_are_not_budget_refusals() {
        let parsed = crate::manifest::parse(
            br#"{
                "version":1,"language":"js",
                "original":{"entry":"f","code":"function f(x){return x;}"},
                "candidates":[
                    {"id":"first","code":"function f(x){return x + 0;}","source":"agent"},
                    {"id":"copy","code":"function f(x){return (x);}","source":"agent"}
                ],
                "inputs":{"cases":[{"args":[1]}],"types":[{"type":"number"}]}
            }"#,
        )
        .unwrap();
        // Produce the mismatch through the real expired-wait drain, then feed
        // that exact failure into selection with an already confirmed finalist.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "read -r phase; printf '%s\\n' '{\"op\":\"check\",\"nonce\":\"test-nonce\",\"checks\":[],\"input_types\":[],\"scaling\":{},\"violation\":null,\"unresolved_name\":false}'; printf 'written\\n' >&2; read -r phase"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut worker = Worker::spawn(command).unwrap();
        *worker.pending_nonce.lock().unwrap() = Some("test-nonce".into());
        let expired = worker.wait_for_reply(Instant::now());
        worker.input.write_all(b"go\n").unwrap();
        let mut marker = String::new();
        BufReader::new(worker.child.stderr.take().unwrap())
            .read_line(&mut marker)
            .unwrap();
        assert_eq!(marker, "written\n");
        let stopped = group_signal(&worker.child, libc::SIGSTOP);
        let late_failure = worker
            .complete_reply_checked(
                expired,
                Some(&json!({"op":"check", "nonce":"test-nonce"})),
                stopped,
                Some(("checks", &[json!({"name":"baseline"})])),
            )
            .unwrap_err();
        assert!(matches!(late_failure, ExecutionFailure::Mismatch { .. }));
        let cases = [
            (
                ExecutionFailure::Error("protocol integrity: extra reply".into()),
                "protocol integrity: extra reply",
                ConfirmationFailureAction::BaselineInvalid,
            ),
            (
                late_failure,
                "late checks correctness mismatch",
                ConfirmationFailureAction::BaselineInvalid,
            ),
            (
                ExecutionFailure::Budget("worker wait reached pair deadline".into()),
                "budget reached",
                ConfirmationFailureAction::Budget,
            ),
        ];
        let (baseline, faster) = (vec![vec![100.0; 3]], vec![vec![10.0; 3]]);
        let thresholds = parsed.manifest.thresholds;
        let mut cache = crate::cache::Session::new(None, &parsed, "test", None, Mode::Quick);
        let baseline_timing = summarize(1, &baseline[0]).unwrap();
        // A baseline cache hit requires fresh evidence for every finalist.
        cache.hits[0] = Some(
            serde_json::from_value(json!({
                "key":"0".repeat(64), "passed":true, "check_digest":"1".repeat(64),
                "timings":[baseline_timing], "samples":[3], "confidence":0.75
            }))
            .unwrap(),
        );
        assert!(cache.needs_confirmation(1));
        let evaluations = ["first", "copy"].map(|id| Evaluation {
            id: id.into(),
            passed: true,
            timings: vec![],
        });
        let decide = |report: &Report<'_>| {
            select_timing(
                report,
                original_timing_eligible(report),
                1,
                &cache,
                &evaluations,
                thresholds,
                || {
                    baseline_incomplete_reason(
                        report.original_measurements.sampling_status.as_deref(),
                        true,
                        "confirmation",
                    )
                },
            )
        };
        // All outcomes can be processed after the same deadline; only a true
        // deadline refusal may leave the earlier confirmed finalist eligible.
        let pair_deadline = Instant::now() - Duration::from_millis(1);
        for (failure, reason, action) in cases {
            let mut report = Report::step1(&parsed, Mode::Quick);
            report.original_measurements.post_timing_checks_passed = true;
            report.original_measurements.timings_per_size = vec![baseline_timing.clone()];
            report.candidates[0].measurements.cache_confirmation =
                Some(crate::report::CacheConfirmation::measured(
                    &[1],
                    &baseline,
                    &faster,
                    thresholds,
                    Mode::Quick,
                ));
            assert_eq!(decide(&report).winner, "first");
            assert!(Instant::now() >= pair_deadline);
            assert_eq!(
                record_confirmation_failure(
                    &mut report,
                    2,
                    (0, failure),
                    Some(vec![8]),
                    &mut Vec::new()
                ),
                action
            );
            assert_eq!(
                report.candidates[1].reason.as_deref(),
                (action == ConfirmationFailureAction::Budget)
                    .then_some("not selected: cache confirmation incomplete (budget reached)")
            );
            let expected_status = (action == ConfirmationFailureAction::BaselineInvalid)
                .then(|| format!("cache confirmation: {reason}"));
            assert_eq!(
                report.original_measurements.sampling_status,
                expected_status
            );
            assert_eq!(
                report.original_measurements.post_timing_checks_passed,
                action == ConfirmationFailureAction::Budget
            );
            let confirmation = report.candidates[1]
                .measurements
                .cache_confirmation
                .as_ref()
                .unwrap();
            assert_eq!(confirmation.reason.as_deref(), Some(reason));
            assert_eq!(confirmation.calibrated_iterations_per_size, [8]);
            assert!(!confirmation.confirmed);
            let decision = decide(&report);
            if let Some(status) = expected_status {
                assert_eq!(decision.winner, "original");
                assert_eq!(
                    decision.reason,
                    format!("baseline_timing_incomplete: {status}")
                );
            } else {
                assert_eq!(decision.winner, "first");
            }
        }
    }

    #[test]
    fn confirmation_cleanup_preserves_original_failure_after_early_exit() {
        // A candidate startup failure has only the original and oracle to
        // finish; preflight and sample failures have all three workers.
        for started in [2, 3] {
            for early_failure in [
                ExecutionFailure::Budget("pair deadline".into()),
                ExecutionFailure::Error("candidate failed".into()),
            ] {
                let mut finished = Vec::new();
                let original_integrity = "protocol integrity: unsolicited trailing reply";
                let failures = [0, 0, 1][..started].iter().copied().enumerate().filter_map(
                    |(slot, variant)| {
                        finished.push(variant);
                        match slot {
                            1 => {
                                Some((variant, ExecutionFailure::Error(original_integrity.into())))
                            }
                            2 => Some((
                                variant,
                                ExecutionFailure::Error("candidate trailing failure".into()),
                            )),
                            _ => None,
                        }
                    },
                );
                let result =
                    retain_confirmation_failure(Err::<(), _>((1, early_failure)), failures);
                assert_eq!(finished, [0, 0, 1][..started]);
                let (variant, failure) = result.unwrap_err();
                assert_eq!(variant, 0);
                assert!(
                    matches!(failure, ExecutionFailure::Error(reason) if reason == original_integrity)
                );
            }
        }
    }

    #[test]
    fn confirmation_dispatch_alternates_ab_then_ba_at_every_size() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        for round in 0..2 {
            let points = confirmation_lap(
                2,
                round,
                || true,
                |size| {
                    events.borrow_mut().push((size, "oracle"));
                    Ok::<_, ()>(size)
                },
                |size, actor, expected, _| {
                    assert_eq!(size, *expected);
                    events.borrow_mut().push((size, ["A", "B"][actor]));
                    Ok(Some(actor))
                },
            )
            .unwrap();
            assert_eq!(points, Some(vec![[0, 1]; 2]));
        }
        assert_eq!(
            events.into_inner(),
            [
                (0, "oracle"),
                (0, "A"),
                (0, "B"),
                (1, "oracle"),
                (1, "A"),
                (1, "B"),
                (0, "oracle"),
                (0, "B"),
                (0, "A"),
                (1, "oracle"),
                (1, "B"),
                (1, "A"),
            ]
        );
    }

    #[test]
    fn confirmation_cutoff_between_dispatches_discards_the_entire_lap() {
        use std::cell::RefCell;
        let schedule = [
            (0, "oracle"),
            (0, "A"),
            (0, "B"),
            (1, "oracle"),
            (1, "A"),
            (1, "B"),
        ];
        // Exercise cutoff before every dispatch, including after a finished
        // size and between the actors in a later size, with no real clock.
        for cutoff in 0..schedule.len() {
            let events = RefCell::new(Vec::new());
            let points = confirmation_lap(
                2,
                0,
                || events.borrow().len() < cutoff,
                |size| {
                    events.borrow_mut().push((size, "oracle"));
                    Ok::<_, ()>(())
                },
                |size, actor, _, _| {
                    events.borrow_mut().push((size, ["A", "B"][actor]));
                    Ok(Some(actor))
                },
            )
            .unwrap();
            assert!(points.is_none(), "partial lap was admitted at {cutoff}");
            assert_eq!(events.into_inner(), schedule[..cutoff]);
        }
    }

    #[test]
    fn native_parent_walls_charge_extra_candidate_phase_work() {
        let original = BatchMeasurement {
            body_us: 60.0,
            work_wall_us: 100.0,
            rpc_ns: 100_000,
            calls: 1,
            phases_ns: [10_000, 20_000, 10_000],
        };
        let upper = std::array::from_fn(|phase| original.phase_us(phase));
        assert_eq!(original.parent_wall_us(&upper), 60.0);
        for phase in 0..3 {
            let mut candidate = BatchMeasurement {
                body_us: 10.0,
                rpc_ns: 110_000,
                ..original
            };
            candidate.phases_ns[phase] += 60_000;
            // Subtracting all candidate overhead would falsely report 10us.
            assert_eq!(candidate.parent_wall_us(&upper), 70.0);
            let timing = |median_us| Timing {
                samples: 128,
                size: 1000,
                median_us,
                confidence_us: ConfidenceRange {
                    lower: median_us,
                    upper: median_us,
                },
            };
            let baseline = [timing(original.parent_wall_us(&upper))];
            let measured = Evaluation {
                id: "candidate".into(),
                passed: true,
                timings: vec![timing(candidate.parent_wall_us(&upper))],
            };
            assert!(!native_wall_qualifies(
                &baseline,
                &measured,
                crate::manifest::Thresholds::default(),
                Mode::Precise
            ));
        }
    }
    #[test]
    fn native_phase_caps_use_the_original_distribution_and_charge_both_sides() {
        let original: Vec<_> = (10..18)
            .map(|value| {
                let calls = if value % 2 == 0 { 1 } else { 2 };
                let phases_ns =
                    [value * 1000, value * 2000, value * 3000].map(|ns| ns * calls as u64);
                BatchMeasurement {
                    body_us: 10.0,
                    work_wall_us: 200.0,
                    rpc_ns: 10_000 * calls as u64 + phases_ns.iter().sum::<u64>(),
                    calls,
                    phases_ns,
                }
            })
            .collect();
        let upper = native_phase_upper_bounds(&original).unwrap();
        assert_eq!(upper, [17.0, 34.0, 51.0]);
        // Higher than one paired observation, but inside the original interval.
        let candidate = BatchMeasurement {
            body_us: 10.0,
            work_wall_us: 82.0,
            rpc_ns: 82_000,
            calls: 1,
            phases_ns: [12_000, 24_000, 36_000],
        };
        assert_eq!(candidate.parent_wall_us(&upper), 10.0);
        assert_eq!(candidate.excess_trusted_phase_us(&upper), 0.0);
        // Above the shared bound remains charged even to an original outlier.
        let outlier = BatchMeasurement {
            phases_ns: [30_000, 60_000, 90_000],
            rpc_ns: 190_000,
            ..candidate
        };
        assert_eq!(outlier.parent_wall_us(&upper), 88.0);
        assert_eq!(outlier.excess_trusted_phase_us(&upper), 78.0);
        assert_eq!(
            native_phase_excess_medians(&[outlier], &upper),
            [13.0, 26.0, 39.0]
        );
        assert_eq!(
            native_phase_excess_medians(&[candidate, outlier], &upper),
            [6.5, 13.0, 19.5]
        );
        assert_eq!(native_excess_median(&[candidate, outlier], &upper), 39.0);
        let native = vec![vec![original], vec![vec![candidate]]];
        let mut parent = vec![vec![vec![]]; 2];
        refresh_native_parent_size(&native, &mut parent, 0);
        assert!(parent[0][0].iter().all(|value| *value == 10.0));
        assert_eq!(parent[1][0], vec![10.0]);
        assert!(native_phase_upper_bounds(&native[0][0][..2]).is_none());
    }
    #[test]
    fn native_phase_intervals_are_bounded_by_both_observers() {
        let valid = json!({"phases_ns":[10,20,30],"total_ns":80});
        assert_eq!(trusted_phase_intervals(&valid, 100).unwrap(), [10, 20, 30]);
        for invalid in [
            json!({"phases_ns":[10,20,30],"total_ns":59}),
            json!({"phases_ns":[10,20,30],"total_ns":101}),
            json!({"phases_ns":[10,20],"total_ns":80}),
            json!({"phases_ns":[u64::MAX,1,0],"total_ns":u64::MAX}),
        ] {
            assert!(trusted_phase_intervals(&invalid, 100).is_err());
        }
    }
    #[test]
    fn primary_active_check_reserve_and_exhaustion_reason() {
        use std::time::Duration;
        let primary = [
            Duration::from_millis(100),
            Duration::from_millis(900),
            Duration::from_millis(300),
        ];
        assert_eq!(
            super::post_check_reserve(&primary, &[true, false, true]),
            Duration::from_millis(600)
        );
        assert_eq!(
            super::post_check_reserve(&primary, &[false, false, false]),
            Duration::from_millis(100)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let before_failure = super::sampling_cutoff(deadline, &primary, &[true, true, true]);
        let after_failure = super::sampling_cutoff(deadline, &primary, &[true, false, true]);
        assert_eq!(
            after_failure.duration_since(before_failure),
            Duration::from_millis(1125)
        );
        assert_eq!(
            deadline.duration_since(after_failure),
            Duration::from_millis(800)
        );
        let reason = super::checks_budget_reason(true).unwrap();
        assert!(reason.contains("correctness checks consumed the budget"));
        assert!(reason.contains("calibration and sampling never started"));
        assert_eq!(super::checks_budget_reason(false), None);
    }

    #[test]
    fn python_startup_budget_is_distinct_from_correctness_budget() {
        assert_eq!(
            super::pre_sampling_budget_reason(false, true),
            Some("quick budget exhausted during interpreter startup; use precise")
        );
        assert_eq!(
            super::pre_sampling_budget_reason(true, true),
            Some("quick budget exhausted during interpreter startup; use precise")
        );
        assert_eq!(super::pre_sampling_budget_reason(false, false), None);
        assert_eq!(
            super::pre_sampling_budget_reason(true, false),
            Some(super::CHECKS_EXHAUSTED)
        );
    }

    // End-to-end positive counterpart: tests/python.rs normal-size precise wins.
    #[test]
    fn native_selection_requires_independent_parent_wall_gain() {
        let timing = |value| Timing {
            samples: 128,
            size: 1000,
            median_us: value,
            confidence_us: ConfidenceRange {
                lower: value,
                upper: value,
            },
        };
        let baseline = vec![timing(100.0)];
        let mut candidate = Evaluation {
            id: "candidate".into(),
            passed: true,
            timings: vec![timing(50.0)],
        };
        let thresholds = crate::manifest::Thresholds::default();
        assert_eq!(
            selection::select(
                &baseline,
                std::slice::from_ref(&candidate),
                thresholds,
                Mode::Precise
            )
            .winner,
            "candidate"
        );
        candidate.timings = vec![timing(125.0)];
        assert!(!native_wall_qualifies(
            &[timing(120.0)],
            &candidate,
            thresholds,
            Mode::Precise
        ));
        candidate.timings = vec![timing(70.0)];
        assert!(native_wall_qualifies(
            &[timing(120.0)],
            &candidate,
            thresholds,
            Mode::Precise
        ));
    }
    #[test]
    fn specific_post_timing_failure_precedes_budget_label() {
        let reason =
            "post-timing checks, variant original: size index 2, case size:100000: timeout";
        assert_eq!(
            super::baseline_incomplete_reason(Some(reason), true, "timing"),
            reason
        );
        assert!(
            super::baseline_incomplete_reason(None, true, "calibration")
                .starts_with("calibration: wall budget cap")
        );
    }

    #[test]
    fn outcome_signature_requires_both_exact_digests() {
        let hash = "a".repeat(64);
        let valid = serde_json::json!({"outcome":hash,"arguments":hash});
        assert!(super::valid_outcome_hash(&valid));
        assert!(!super::valid_outcome_hash(&serde_json::json!(hash)));
        assert!(!super::valid_outcome_hash(
            &serde_json::json!({"outcome":hash})
        ));
        assert!(!super::valid_outcome_hash(
            &serde_json::json!({"outcome":hash,"arguments":"bad"})
        ));
        assert!(!super::valid_outcome_hash(
            &serde_json::json!({"outcome":hash,"arguments":hash,"extra":true})
        ));
    }
    use super::*;
    #[test]
    fn formatter_failure_diagnostics_are_single_line_bounded_and_path_sanitized() {
        let repo = Path::new("/repo");
        let copy = Path::new("/work");
        for stderr in [
            r"Error: /tmp/PRIVATE/secret.ts",
            r"Error: /repo-PRIVATE/secret.ts",
            r"Error: '../PRIVATE/secret.ts'",
            r"Error: C:\PRIVATE\secret.ts",
            r"Error: \\PRIVATE\secret.ts",
            r"Error: '/tmp/PRIVATE space/secret.ts'",
        ] {
            let output = StyleOutput {
                status: Some(2),
                stdout: String::new(),
                stderr: stderr.into(),
            };
            let reason = formatter_failure(&output, repo, copy);
            assert!(
                !reason.contains("PRIVATE") && !reason.contains("space/secret"),
                "{reason}"
            );
            assert!(reason.contains("exit 2"));
        }
        let output = StyleOutput {
            status: Some(2),
            stdout: String::new(),
            stderr: format!(
                "\u{1b}[31mSyntaxError: {}\u{1b}[0m\nsecond line omitted",
                "x".repeat(600)
            ),
        };
        let reason = formatter_failure(&output, repo, copy);
        assert!(
            reason.chars().count() <= 260
                && !reason.contains(['\u{1b}', '\n'])
                && !reason.contains("second line")
        );
        assert!(reason.contains("SyntaxError"));
    }

    #[test]
    #[cfg(unix)]
    fn style_parent_never_follows_rewritten_copy_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let copy = root.join("copy");
        let outside = root.join("outside");
        fs::create_dir(&copy).unwrap();
        fs::create_dir(&outside).unwrap();
        let secret = outside.join("secret");
        fs::write(&secret, "untouched").unwrap();
        let file = copy.join("file");
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        style_write(&copy, &file, b"inside").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "untouched");
        std::os::unix::fs::symlink(&outside, copy.join("src")).unwrap();
        assert!(style_write(&copy, &copy.join("src/secret"), b"bad").is_err());
        fs::rename(&copy, root.join("old-copy")).unwrap();
        std::os::unix::fs::symlink(&outside, &copy).unwrap();
        assert!(style_write(&copy, &copy.join("secret"), b"bad").is_err());
        assert_eq!(fs::read_to_string(secret).unwrap(), "untouched");
    }
    #[test]
    fn style_diagnostics_ignore_old_locations_and_classify_infrastructure() {
        let a = diagnostics("tsc", Some(1), "src/a.ts(1,2): error TS6133: unused f").unwrap();
        let b = diagnostics("tsc", Some(1), "src/a.ts(999,100): error TS6133: unused f").unwrap();
        assert_eq!(a, b);
        assert!(diagnostics("tsc", Some(1), "error TS5083: Cannot read config").is_err());
        assert!(diagnostics("eslint", Some(2), "Cannot find module plugin").is_err());
        assert!(
            diagnostics(
                "tsc",
                Some(2),
                "src/a.ts(1,2): error TS2307: Cannot find module missing"
            )
            .is_ok()
        );
        let fatal = json!([{"messages":[{"ruleId":null,"severity":2,"fatal":true,"message":"Parsing error: new candidate syntax"}]}]);
        assert_eq!(
            diagnostics("eslint", Some(1), &fatal.to_string())
                .unwrap()
                .len(),
            1
        );
        assert!(diagnostics("prettier", Some(1), "formatting").is_ok());
    }
    #[test]
    fn projected_round_counts_only_the_oracle_and_surviving_uncached_batches() {
        // baseline (cache hit), healthy candidate, candidate failing on the
        // second size: the earlier slow observation must not be extrapolated.
        let points = [
            RoundProjection {
                oracle: Duration::from_millis(4),
                calls: 2,
                variant_wall_us: vec![Some(60_000.0), Some(3_000.0), Some(1_000_000.0)],
            },
            RoundProjection {
                oracle: Duration::from_millis(5),
                calls: 1,
                variant_wall_us: vec![Some(60_000.0), Some(7_000.0), None],
            },
        ];
        assert_eq!(
            project_round(&points, &[4, 2], &[false, true, false]),
            Duration::from_millis(44)
        );
        assert_eq!(
            project_round(&points, &[4, 2], &[true, true, false]),
            Duration::from_millis(404)
        );
    }

    #[test]
    fn comment_only_guard_does_not_erase_output_literals_or_line_terminators() {
        let code = "function f(){ return /a /*x*\\/ b/.source; }";
        assert_eq!(comparable_source(code, "js"), code);
        for sensitive in [
            "function f(){ return 'a /*x*/ b'; }",
            "function f(){ return /*x\n*/ 1; }",
            "function f(){ return a/**/+b; }",
        ] {
            assert_eq!(comparable_source(sensitive, "js"), sensitive);
        }
        assert_eq!(
            comparable_source("function f(){ return 1; /*x*/ }", "js"),
            "function f(){ return 1; }"
        );
    }

    #[test]
    fn calibration_targets_time_with_memory_and_wall_caps() {
        assert_eq!(calibrate_iterations(1000.0, 1500.0, 10, 60_000.0), 20);
        assert_eq!(calibrate_iterations(0.1, 100.0, 100_000, 60_000.0), 1);
        assert_eq!(calibrate_iterations(1.0, 1000.0, 10, 5_000.0), 5);
        assert_eq!(calibrate_iterations(100_000.0, 100_000.0, 10, 1.0), 1);
    }
    #[test]
    fn calibration_amortizes_fast_candidates_without_relaxing_caps() {
        let baseline = calibrate_iterations(500.0, 550.0, 1, 1_000_000.0);
        assert_eq!(baseline, 40);
        let count = amortize_iterations(
            baseline,
            MIN_FAST_SAMPLE_WORK_US,
            1.0,
            550.0,
            1,
            1_000_000.0,
        );
        assert_eq!(count, 1000);
        assert!(count as f64 >= MIN_FAST_SAMPLE_WORK_US);
        assert_eq!(
            amortize_iterations(
                baseline,
                MIN_FAST_SAMPLE_WORK_US,
                1.0,
                550.0,
                100_000,
                1_000_000.0
            ),
            1
        );
        assert_eq!(
            amortize_iterations(baseline, MIN_FAST_SAMPLE_WORK_US, 1.0, 550.0, 1, 550.0),
            1
        );
    }

    #[test]
    fn partial_round_budget_cap_preserves_all_previous_samples() {
        let mut samples = vec![
            vec![vec![1.0; 4], vec![1.0; 3], vec![1.0; 3]],
            vec![vec![2.0; 3]; 3],
        ];
        retain_complete_rounds(&mut samples, &[true, true]);
        assert!(samples.iter().flatten().all(|s| s.len() == 3));
    }
    #[test]
    fn permission_probe_fails_closed() {
        assert!(validate_permission_probe(&json!({"permission":false})).is_ok());
        for value in [
            json!({"permission":true}),
            json!({}),
            json!({"permission":"false"}),
        ] {
            assert_eq!(
                validate_permission_probe(&value).unwrap_err().code,
                ExitCode::RuntimeUnavailable
            );
        }
    }
    #[test]
    fn median_and_intervals_are_bounded() {
        assert!(summarize(10, &[1.0, 2.0]).is_none());
        assert!(summarize(10, &[1.0, f64::NAN, 3.0]).is_none());
        let t = summarize(10, &[5.0, 1.0, 3.0]).unwrap();
        assert_eq!(t.median_us, 3.0);
        assert_eq!(t.confidence_us.lower, 1.0);
        assert_eq!(t.confidence_us.upper, 5.0);
        let t = summarize(10, &(1..=28).map(f64::from).collect::<Vec<_>>()).unwrap();
        assert_eq!(t.median_us, 14.5);
        assert!(t.confidence_us.lower > 1.0 && t.confidence_us.upper < 28.0);
    }
    #[test]
    fn profile_denies_network_and_has_no_general_write_or_exec() {
        let p = profile(Path::new("/opt/node"), &[Path::new("/a/code")], None);
        assert!(p.contains("(deny default)"));
        assert!(p.contains("(deny network*)"));
        assert!(!p.contains("file-write"));
        assert!(p.contains("(allow process-exec (literal \"/opt/node\"))"));
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn protocol_rejects_wrong_nonce_extra_frames_and_timing_forgery() {
        let node = find_node().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join("protocol.sb");
        put(&policy, profile(&node, &[], None)).unwrap();
        for (body, op) in [
            (
                "console.log(JSON.stringify({nonce:'wrong',op:'progress',case:'edge:0',size_index:null}));console.log(JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,prepared:true}))",
                "prepare",
            ),
            (
                "console.log(JSON.stringify({nonce:r.nonce,op:'progress',case:'edge:0',size_index:4}));console.log(JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,prepared:true}))",
                "prepare",
            ),
            (
                "console.log(JSON.stringify({nonce:'wrong',op:r.op,violation:null,unresolved_name:false,prepared:true}))",
                "prepare",
            ),
            (
                "const a=JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,prepared:true});process.stdout.write(a+'\\n'+a+'\\n')",
                "prepare",
            ),
            (
                "console.log(JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,prepared:true,extra:1}))",
                "prepare",
            ),
            (
                "setTimeout(()=>console.log(JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,us:0.0001})),30)",
                "call",
            ),
        ] {
            let script = format!(
                "require('node:readline').createInterface({{input:process.stdin}}).on('line',s=>{{const r=JSON.parse(s);{body}}})"
            );
            let mut c = command(&node, &policy, dir.path());
            c.args(["-e", &script]);
            let mut worker = Worker::spawn(c).unwrap();
            let result = worker.request(json!({"op":op}), Instant::now() + Duration::from_secs(2));
            match result {
                Ok(_) => assert!(worker.finish().is_err(), "extra frame accepted"),
                Err(error) if op == "call" => assert!(error.contains("timing integrity")),
                Err(_) => {}
            }
        }
        assert!(check_timing_integrity(1.0, 5000.0).is_ok());
        assert!(check_timing_integrity(1.0, 1_000_000.0).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn idle_workers_are_stopped_and_resumed_for_requests() {
        let node = find_node().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join("pause.sb");
        put(&policy, profile(&node, &[], None)).unwrap();
        let mut c = command(&node, &policy, dir.path());
        c.args(["-e","setInterval(()=>{},1);require('node:readline').createInterface({input:process.stdin}).on('line',s=>{const r=JSON.parse(s);console.log(JSON.stringify({nonce:r.nonce,op:r.op,violation:null,unresolved_name:false,prepared:true}))})"]);
        let mut worker = Worker::spawn(c).unwrap();
        for _ in 0..2 {
            worker
                .request(
                    json!({"op":"prepare"}),
                    Instant::now() + Duration::from_secs(2),
                )
                .unwrap();
            let state = Command::new("/bin/ps")
                .args(["-o", "state=", "-p", &worker.child.id().to_string()])
                .output()
                .unwrap();
            assert!(
                String::from_utf8_lossy(&state.stdout)
                    .trim_start()
                    .starts_with('T')
            );
        }
        worker.finish().unwrap();
    }

    #[test]
    fn native_sandbox_blocks_tcp_fetch_fs_writes_and_children() {
        use std::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        fs::write(&secret, "secret").unwrap();
        let target = outside.path().join("escaped");
        let node = find_node().unwrap();
        let policy = dir.path().join("sandbox.sb");
        put(&policy, profile(&node, &[], None)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let scripts = [
            format!("const s=require('node:net').connect({port},'127.0.0.1');s.on('connect',()=>{{console.log(JSON.stringify({{escaped:true}}));s.end()}});s.on('error',e=>console.log(JSON.stringify({{code:e.code}})))"),
            format!("fetch('http://127.0.0.1:{port}').then(()=>console.log(JSON.stringify({{escaped:true}}))).catch(e=>console.log(JSON.stringify({{code:e.cause?.code}})))"),
            format!("try{{require('node:fs').readFileSync({}) ;console.log(JSON.stringify({{escaped:true}}))}}catch(e){{console.log(JSON.stringify({{code:e.code}}))}}", json!(secret)),
            format!("try{{require('node:fs').writeFileSync({},'escaped');console.log(JSON.stringify({{escaped:true}}))}}catch(e){{console.log(JSON.stringify({{code:e.code}}))}}", json!(target)),
            "try{require('node:child_process').execFileSync('/bin/echo',['escaped']);console.log(JSON.stringify({escaped:true}))}catch(e){console.log(JSON.stringify({code:e.code}))}".to_owned(),
        ];
        let mut env_probe = command(&node, &policy, dir.path());
        env_probe.args([
            "-e",
            "console.log(JSON.stringify({keys:Object.keys(process.env).sort()}))",
        ]);
        let mut env_probe = Worker::spawn(env_probe).unwrap();
        let env_result = env_probe
            .receive(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(env_result["keys"], json!(["HOME", "LANG", "TMPDIR", "TZ"]));
        drop(env_probe);
        for (index, script) in scripts.iter().enumerate() {
            let mut c = command(&node, &policy, dir.path());
            c.args(["-e", script]);
            let mut worker = Worker::spawn(c).unwrap();
            let result = worker
                .receive(Instant::now() + Duration::from_secs(2))
                .unwrap();
            assert_ne!(result["escaped"], true, "{index}: {result}");
            let code = result["code"].as_str().unwrap();
            assert!(
                matches!(code, "EPERM" | "EACCES" | "ERR_ACCESS_DENIED"),
                "{index}: {result}"
            );
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!target.exists());
        // Independently test Seatbelt's file rules with Node reads deliberately
        // enabled: a runtime permission-model mistake must not expose this file.
        let mut c = command(&node, &policy, dir.path());
        c.arg("--allow-fs-read=*").args(["-e", &scripts[2]]);
        let mut worker = Worker::spawn(c).unwrap();
        let result = worker
            .receive(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(matches!(result["code"].as_str(), Some("EPERM" | "EACCES")));
        let mut c = command(&node, &policy, dir.path());
        c.arg("--allow-fs-write=*").args(["-e", &scripts[3]]);
        let mut worker = Worker::spawn(c).unwrap();
        let result = worker
            .receive(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(matches!(result["code"].as_str(), Some("EPERM" | "EACCES")));
        assert!(!target.exists());
    }
}
