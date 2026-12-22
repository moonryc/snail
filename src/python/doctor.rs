//! Bounded selected-interpreter startup and fixed-control readiness check.
use super::Metadata;
use super::canonical::{CheckPhase, Prepared};
use super::isolation::{Inventory, install};
use super::native::{self, Loaded};
use crate::error::{Error, ExitCode};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unavailable(message: &str) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}

/// Called only by the hidden doctor dispatcher in a disposable process.
pub(crate) fn run_child(plan: PathBuf, root: PathBuf) -> Result<(), Error> {
    let file =
        std::fs::File::open(plan).map_err(|e| Error::internal("read Python doctor plan", e))?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::internal("read Python doctor plan", e))?;
    if bytes.len() > 1024 * 1024 {
        return Err(unavailable("Python doctor plan exceeds its limit"));
    }
    let metadata: Metadata = serde_json::from_slice(&bytes)
        .map_err(|e| Error::internal("decode Python doctor plan", e))?;
    metadata.validate_identity()?;
    let adapter = native::extract(&root)?
        .canonicalize()
        .map_err(|e| Error::internal("resolve Python adapter", e))?;
    let mut inventory = Inventory::runtime(&metadata)?;
    inventory.add_file(&adapter)?;
    inventory.validate()?;
    let loaded = Loaded::open(&metadata, &adapter)?;
    install(&inventory.profile(&adapter), 3)?;
    let native = loaded.initialize_with_paths(&metadata, 0, &[])?;
    native.timezone("UTC")?;
    native.graph(&[], &[])?;
    native.compile("def f():\n    return None\n", "f")?;
    native.seal()?;
    let prepared = Prepared::new(native.tuple(&[])?)?;
    let invocation = native.invoke(&prepared.args)?;
    if invocation.exception.is_some() {
        return Err(unavailable("Python fixed control raised an exception"));
    }
    let (_, retained) = prepared.complete(&invocation)?;
    let mut phase = CheckPhase::default();
    phase.retain(retained);
    phase.finish(&native)?;
    writeln!(std::io::stdout().lock(), "{{\"ready\":true}}")
        .map_err(|e| Error::internal("write Python doctor response", e))?;
    Ok(())
}

/// The parent owns the temporary root and enforces the existing doctor deadline.
pub(crate) fn check(interpreter: &Path, root: &Path) -> Result<(), Error> {
    let started = Instant::now();
    // Resolve before clearing the child's environment, without dereferencing venv links.
    let base =
        std::env::current_dir().map_err(|e| Error::internal("resolve Python interpreter", e))?;
    let interpreter = super::resolve(interpreter, &base)?;
    let interpreter = if interpreter.is_absolute() {
        interpreter
    } else {
        base.join(interpreter)
    };
    let path = root.join(format!(
        ".python-doctor-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&path)
        .map_err(|e| Error::internal("create Python doctor directory", e))?;
    let temp = Scratch(path);
    let temp_root = temp
        .0
        .canonicalize()
        .map_err(|e| Error::internal("resolve Python doctor directory", e))?;
    let metadata = Metadata::discover(&interpreter, &base)?;
    let plan = temp_root.join("plan.json");
    let bytes = serde_json::to_vec(&metadata)
        .map_err(|e| Error::internal("encode Python doctor plan", e))?;
    if bytes.len() > 1024 * 1024 {
        return Err(unavailable("Python doctor plan exceeds its limit"));
    }
    std::fs::write(&plan, bytes).map_err(|e| Error::internal("write Python doctor plan", e))?;
    if started.elapsed() >= Duration::from_secs(3) {
        return Err(unavailable("Python doctor exceeded its deadline"));
    }
    let mut command = Command::new(
        std::env::current_exe().map_err(|e| Error::internal("locate doctor executable", e))?,
    );
    command
        .arg("__snail-python-doctor")
        .arg(plan)
        .arg(temp_root)
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| unavailable("cannot start Python doctor worker"))?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| unavailable("cannot read Python doctor worker"))?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take(4097).read_to_end(&mut bytes);
        let status = child.wait();
        let ready = read.is_ok()
            && bytes.len() <= 4096
            && status.is_ok_and(|s| s.success())
            && serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|v| v["ready"] == true);
        let _ = tx.send(ready);
    });
    let remaining = Duration::from_secs(3).saturating_sub(started.elapsed());
    let response = rx.recv_timeout(remaining);
    let ready = response.as_ref().is_ok_and(|ready| *ready);
    #[cfg(unix)]
    if response.is_err()
        && let Ok(pid) = i32::try_from(pid)
    {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: this process group was created for the owned child.
        unsafe {
            kill(-pid, 9);
        }
    }
    if ready {
        Ok(())
    } else {
        Err(unavailable(
            "selected Python worker failed or exceeded the doctor deadline",
        ))
    }
}
