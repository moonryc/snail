//! Opt-out, bounded, metadata-only local usage journal. Never report errors to callers.
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Serialize)]
pub struct Usage {
    pub timestamp: String,
    pub tool_version: &'static str,
    pub mode: &'static str,
    pub language: Option<&'static str>,
    pub exit_code: u8,
    pub win: bool,
    pub candidate_count: usize,
    pub wall_ms: u128,
    pub manifest_hash: Option<String>,
    #[serde(skip)]
    protected: Vec<Identity>,
}
impl Usage {
    pub fn new(mode: &'static str) -> Self {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            timestamp: chrono::DateTime::from_timestamp(seconds as i64, 0)
                .map(|t| t.to_rfc3339())
                .unwrap_or_default(),
            tool_version: env!("CARGO_PKG_VERSION"),
            mode,
            language: None,
            exit_code: 0,
            win: false,
            candidate_count: 0,
            wall_ms: 0,
            manifest_hash: None,
            protected: Vec::new(),
        }
    }
    pub fn protect_file(&mut self, file: &std::fs::File) {
        if let Ok(metadata) = file.metadata() {
            self.protected.push(Identity::of(&metadata));
        }
    }
    pub fn protect_path(&mut self, path: &Path) {
        if let Ok(metadata) = fs::metadata(path) {
            self.protected.push(Identity::of(&metadata));
        }
    }
    /// Include declared ranges even if later manifest validation fails.
    pub fn protect_sources(&mut self, input: &[u8], base: &Path) {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(input) else {
            return;
        };
        for variant in std::iter::once(&value["original"])
            .chain(value["candidates"].as_array().into_iter().flatten())
        {
            if let Some(path) = variant["code_file"]["path"].as_str() {
                self.protect_path(&base.join(path));
            }
        }
    }
    fn refuse_alias(&self, metadata: &fs::Metadata) -> std::io::Result<()> {
        if self.protected.contains(&Identity::of(metadata)) {
            Err(std::io::Error::other("journal aliases read-only input"))
        } else {
            Ok(())
        }
    }
    pub fn finish(&mut self, disabled: bool, start: Instant, exit_code: u8) {
        self.exit_code = exit_code;
        self.wall_ms = start.elapsed().as_millis();
        if !disabled && let Some(path) = path() {
            let _ = append(&path, self, MAX_BYTES);
        }
    }
}

#[derive(PartialEq)]
struct Identity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}
impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

pub fn path() -> Option<PathBuf> {
    match std::env::var_os("SNAIL_USAGE_LOG") {
        Some(value) if value == "off" => None,
        Some(value) => Some(PathBuf::from(value)),
        None => std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("snail/usage.jsonl"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|h| !h.is_empty())
                    .map(|h| PathBuf::from(h).join(".local/state/snail/usage.jsonl"))
            }),
    }
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        // Refuse final-component symlinks, including dangling links.
        #[cfg(target_os = "macos")]
        options.custom_flags(0x100);
        #[cfg(target_os = "linux")]
        options.custom_flags(0x20000);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::other("journal must be private"));
        }
    }
    Ok(file)
}

// Acknowledged offsets avoid losing a marker appended during a successful
// writer's I/O. Only dots (drops) and @<offset> acknowledgements live in .lock.
fn pending_drops(lock: &std::fs::File) -> std::io::Result<(usize, usize)> {
    let mut reader = lock.try_clone()?;
    reader.rewind()?;
    let mut bytes = Vec::new();
    reader.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(std::io::Error::other("journal lock metadata too large"));
    }
    let acknowledged = bytes
        .iter()
        .rposition(|b| *b == b'@')
        .and_then(|index| {
            let raw = bytes.get(index + 1..index + 21)?;
            let n: usize = std::str::from_utf8(raw).ok()?.parse().ok()?;
            (n <= index).then_some(n)
        })
        .unwrap_or(0);
    Ok((
        bytes[acknowledged..].iter().filter(|b| **b == b'.').count(),
        bytes.len(),
    ))
}
fn acknowledge(lock: &std::fs::File, offset: usize) -> std::io::Result<()> {
    let marker = format!("@{offset:020}\n");
    if (&*lock).write(marker.as_bytes())? != marker.len() {
        return Err(std::io::Error::other("short drop acknowledgement"));
    }
    Ok(())
}

fn append(path: &Path, usage: &Usage, cap: u64) -> std::io::Result<()> {
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    let mut old = path.as_os_str().to_os_string();
    old.push(".1");
    // Check all three before even creating/opening the lock. Follow hard links
    // and final symlinks for alias identity; open() separately refuses symlinks.
    for target in [path, Path::new(&lock_name), Path::new(&old)] {
        if let Ok(metadata) = fs::metadata(target) {
            usage.refuse_alias(&metadata)?;
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = open(Path::new(&lock_name))?;
    usage.refuse_alias(&lock.metadata()?)?;
    let deadline = Instant::now() + std::time::Duration::from_millis(50);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => {
                // Persist timeout accounting across CLI processes.
                let _ = (&lock).write(b".");
                return Err(std::io::Error::other(error));
            }
        }
    }
    let mut value = serde_json::to_value(usage)?;
    let (dropped, offset) = pending_drops(&lock)?;
    value["dropped"] = serde_json::json!(dropped);
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    let mut file = open(path)?;
    usage.refuse_alias(&file.metadata()?)?;
    if file.metadata()?.len() + line.len() as u64 > cap {
        if let Ok(metadata) = fs::metadata(Path::new(&old)) {
            usage.refuse_alias(&metadata)?;
        }
        fs::rename(path, Path::new(&old))?;
        file = open(path)?;
        usage.refuse_alias(&file.metadata()?)?;
    }
    // Exactly one O_APPEND write; no write_all retry that could interleave records.
    if file.write(&line)? != line.len() {
        return Err(std::io::Error::other("short journal write"));
    }
    if dropped > 0 {
        acknowledge(&lock, offset)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn journal_schema_rotation_and_privacy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let mut usage = Usage::new("quick");
        usage.language = Some("ts");
        usage.manifest_hash = Some("a".repeat(64));
        append(&path, &usage, 500).unwrap();
        append(&path, &usage, 500).unwrap();
        append(&path, &usage, 500).unwrap();
        assert!(dir.path().join("usage.jsonl.1").is_file());
        for name in ["usage.jsonl", "usage.jsonl.1"] {
            for line in fs::read_to_string(dir.path().join(name)).unwrap().lines() {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(v.as_object().unwrap().len(), 10);
                assert_eq!(v["language"], "ts");
                assert!(v.get("code").is_none());
            }
        }
    }
    #[test]
    #[cfg(unix)]
    fn journal_refuses_symlink_and_public_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sentinel");
        fs::write(&target, "unchanged").unwrap();
        let path = dir.path().join("usage.jsonl");
        symlink(&target, &path).unwrap();
        assert!(append(&path, &Usage::new("quick"), MAX_BYTES).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
        fs::remove_file(&path).unwrap();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append(&path, &Usage::new("quick"), MAX_BYTES).is_err());
    }

    #[test]
    fn lock_timeout_is_counted_in_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let lock = open(&dir.path().join("usage.jsonl.lock")).unwrap();
        lock.lock().unwrap();
        assert!(append(&path, &Usage::new("quick"), MAX_BYTES).is_err());
        drop(lock);
        append(&path, &Usage::new("quick"), MAX_BYTES).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(fs::read_to_string(path).unwrap().trim()).unwrap();
        assert_eq!(value["dropped"], 1);
        append(
            &dir.path().join("usage.jsonl"),
            &Usage::new("quick"),
            MAX_BYTES,
        )
        .unwrap();
        let all = fs::read_to_string(dir.path().join("usage.jsonl")).unwrap();
        let next: serde_json::Value = serde_json::from_str(all.lines().last().unwrap()).unwrap();
        assert_eq!(next["dropped"], 0);
    }
    #[test]
    fn concurrent_appends_are_complete_json_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let barrier = std::sync::Barrier::new(20);
        std::thread::scope(|scope| {
            let barrier = &barrier;
            let workers: Vec<_> = (0..20)
                .map(|_| {
                    let path = &path;
                    scope.spawn(move || {
                        barrier.wait();
                        let _ = append(path, &Usage::new("quick"), MAX_BYTES);
                    })
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
        });
        let text = fs::read_to_string(path).unwrap();
        let lock = open(&dir.path().join("usage.jsonl.lock")).unwrap();
        let total_dropped = fs::read(dir.path().join("usage.jsonl.lock"))
            .unwrap()
            .iter()
            .filter(|b| **b == b'.')
            .count();
        let (dropped, _) = pending_drops(&lock).unwrap();
        assert_eq!(text.lines().count() + total_dropped, 20);
        append(
            &dir.path().join("usage.jsonl"),
            &Usage::new("quick"),
            MAX_BYTES,
        )
        .unwrap();
        let all = fs::read_to_string(dir.path().join("usage.jsonl")).unwrap();
        let next: serde_json::Value = serde_json::from_str(all.lines().last().unwrap()).unwrap();
        assert_eq!(next["dropped"], dropped);
        for line in text.lines() {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
    }

    #[test]
    fn acknowledgement_preserves_a_racing_timeout_marker() {
        let dir = tempfile::tempdir().unwrap();
        let lock = open(&dir.path().join("lock")).unwrap();
        (&lock).write_all(b".").unwrap();
        let (count, offset) = pending_drops(&lock).unwrap();
        assert_eq!(count, 1);
        (&lock).write_all(b".").unwrap(); // arrived during journal I/O
        acknowledge(&lock, offset).unwrap();
        let (count, offset) = pending_drops(&lock).unwrap();
        assert_eq!(count, 1); // not swallowed by the acknowledgement
        acknowledge(&lock, offset).unwrap();
        assert_eq!(pending_drops(&lock).unwrap().0, 0);
    }
}
