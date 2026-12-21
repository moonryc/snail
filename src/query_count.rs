//! Count SQL calls made by a caller-trusted repository test, never by a sandbox probe.
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::code_file::Range;
use crate::error::{Error, ExitCode};
use crate::report::Workspace;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn refuse(reason: &str) -> Error {
    Error::new(ExitCode::Unsupported, reason)
}
fn default_timeout() -> u64 {
    120
}
fn default_gain() -> f64 {
    0.20
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    kind: String,
    repo: PathBuf,
    test_command: Vec<String>,
    db_url_env: Option<String>,
    code_file: Range,
    candidates: Vec<Candidate>,
    postgres: Template,
    #[serde(default = "default_timeout")]
    timeout_s: u64,
    #[serde(default = "default_gain")]
    min_relative_gain: f64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Template {
    template: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    id: String,
    code: String,
}
#[derive(Serialize)]
pub(crate) struct StatementCount {
    pub statement: String,
    pub calls: u64,
    pub rows: u64,
}
#[derive(Default, Serialize)]
pub(crate) struct DatabaseCounters {
    pub transactions: u64,
    pub tuples_returned: u64,
    pub tuples_fetched: u64,
}
#[derive(Serialize)]
pub(crate) struct Counts {
    pub database_counters: DatabaseCounters,
    pub trustworthy: bool,
    pub calls: u64,
    pub rows: u64,
    pub distinct_statements: usize,
    pub top_statements: Vec<StatementCount>,
}
#[derive(Serialize)]
struct Run {
    passed: bool,
    exit_code: Option<i32>,
    wall_ms: f64,
    counts: Counts,
    reason: Option<String>,
}
#[derive(Serialize)]
struct Variant {
    id: String,
    passed: bool,
    reason: Option<String>,
    runs: Vec<Run>,
}

/// Separate manifest and report contract: timing/cache/known-fix modes do not apply.
pub fn run(
    input: &[u8],
    base: &Path,
    workdir: &Path,
    repo_override: Option<&Path>,
    report: Option<&Path>,
    pg_url: Option<&str>,
    options: crate::sql::RunOptions,
) -> Result<(), Error> {
    let mut manifest: Manifest = serde_json::from_slice(input)
        .map_err(|_| Error::invalid("invalid query_count manifest"))?;
    if manifest.version != 1
        || manifest.kind != "query_count"
        || manifest.repo.as_os_str().is_empty()
        || manifest.test_command.is_empty()
        || manifest
            .test_command
            .iter()
            .any(|s| s.is_empty() || s.contains('\0'))
        || !(1..=600).contains(&manifest.timeout_s)
        || !manifest.min_relative_gain.is_finite()
        || !(0.10..=1.0).contains(&manifest.min_relative_gain)
    {
        return Err(Error::invalid(
            "query_count needs version 1, nonempty test_command argv, timeout_s 1..600 and min_relative_gain 0.10..1",
        ));
    }
    let env = manifest
        .db_url_env
        .as_deref()
        .filter(|s| crate::manifest::is_identifier(s))
        .ok_or_else(|| refuse("db_url_env missing"))?;
    // Never allow the URL to masquerade as executable-search/runtime configuration.
    if ["PATH", "LANG", "TZ", "HOME", "TMPDIR"].contains(&env) {
        return Err(refuse(
            "db_url_env conflicts with the minimal environment allowlist",
        ));
    }
    for arg in &manifest.test_command {
        if arg.contains("://") {
            return Err(refuse("a URL in the command"));
        }
        if has_host_port(arg) {
            return Err(refuse("a host:port in the command is not the clone"));
        }
    }
    if manifest.candidates.len() > 16 {
        return Err(refuse("query_count supports at most 16 candidates"));
    }
    let mut ids = BTreeSet::new();
    for c in &manifest.candidates {
        if c.id.trim().is_empty()
            || c.id == "original"
            || !ids.insert(&c.id)
            || c.code.trim().is_empty()
        {
            return Err(Error::invalid(
                "candidate IDs must be unique, nonblank and not original; code must be nonblank",
            ));
        }
        if c.code.len() > 256 * 1024 {
            return Err(refuse("candidate exceeds 256 KiB"));
        }
        if !crate::code_file::function_shape(&c.code) {
            return Err(Error::invalid(
                "candidate must contain one complete function declaration or binding",
            ));
        }
    }
    if let Some(repo) = repo_override {
        manifest.repo = repo.to_path_buf();
    }
    let repo =
        fs::canonicalize(base.join(&manifest.repo)).map_err(|_| refuse("the repo copy fails"))?;
    crate::execution::reject_repo_overlap(workdir, &repo)?;
    let relative = &manifest.code_file.path;
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(Error::invalid(
            "query_count code_file.path must be repo-relative without traversal",
        ));
    }
    let (original, _) = crate::code_file::read(&manifest.code_file, &repo, "js")?;
    if !crate::code_file::function_shape(&original) {
        return Err(Error::invalid(
            "code_file range must contain one complete function declaration or binding",
        ));
    }
    let workspace = Workspace::create(workdir)?;
    workspace.validate_report_path(report)?;
    let files = repository_files(&repo)?;
    if !files.contains(relative) {
        return Err(refuse("the repo copy fails"));
    }
    let source_hash = fingerprint(&repo, &files)?;
    let source =
        fs::read_to_string(repo.join(relative)).map_err(|_| refuse("the repo copy fails"))?;
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let prefix = lines[..manifest.code_file.start_line - 1].concat();
    let suffix = lines[manifest.code_file.end_line..].concat();
    let url = pg_url.ok_or_else(|| Error::new(ExitCode::Usage, "query_count requires --pg-url"))?;
    crate::sql::CountDatabase::check_server(url, &manifest.postgres.template, options)?;
    let mut variants = Vec::new();
    let codes = std::iter::once(("original", original.as_str())).chain(
        manifest
            .candidates
            .iter()
            .map(|c| (c.id.as_str(), c.code.as_str())),
    );
    for (index, (id, code)) in codes.enumerate() {
        let mut runs = Vec::new();
        for repeat in 0..2 {
            crate::sql::check_interrupted()?;
            let copy = copy_repo(&repo, &files, workspace.root(), index, repeat)?;
            // Copy rather than link every dependency. A writable test can never
            // follow a node_modules link back to the target repository.
            if index != 0 {
                let replacement = format!("{prefix}{}{suffix}", crate::stdout_code(code));
                fs::write(copy.join(relative), replacement)
                    .map_err(|_| refuse("the repo copy fails"))?;
            }
            let mut db =
                crate::sql::CountDatabase::create(url, &manifest.postgres.template, options)?;
            let result = (|| {
                db.reset()?;
                let (passed, exit_code, wall_ms, reason) = execute(
                    &manifest.test_command,
                    &copy,
                    env,
                    &db.url,
                    db.port,
                    manifest.timeout_s,
                )?;
                let counts = db.counts()?;
                let reason = if !counts.trustworthy {
                    Some("query count not trustworthy".into())
                } else {
                    reason
                };
                Ok(Run {
                    passed: passed && counts.trustworthy,
                    exit_code,
                    wall_ms,
                    counts,
                    reason,
                })
            })();
            let cleanup = db.cleanup();
            cleanup?;
            runs.push(result?);
            let unchanged = repository_files(&repo).is_ok_and(|after| {
                after == files && fingerprint(&repo, &after).is_ok_and(|hash| hash == source_hash)
            });
            if !unchanged {
                return Err(refuse(
                    "the test touches anything outside the workdir copy if detectable",
                ));
            }
        }
        let deterministic = runs[0].counts.calls == runs[1].counts.calls;
        let passed = runs.iter().all(|r| r.passed) && deterministic;
        let reason = if runs
            .iter()
            .any(|r| r.reason.as_deref() == Some("query count not trustworthy"))
        {
            Some("query count not trustworthy".into())
        } else if !deterministic {
            Some("nondeterministic query count".into())
        } else if !passed {
            Some("test failed".into())
        } else {
            None
        };
        variants.push(Variant {
            id: id.into(),
            passed,
            reason,
            runs,
        });
    }
    if variants[0].passed {
        for i in 1..variants.len() {
            if variants[i].passed
                && variants[i]
                    .runs
                    .iter()
                    .zip(&variants[0].runs)
                    .any(|(candidate, base)| counter_mismatch(&base.counts, &candidate.counts))
            {
                variants[i].passed = false;
                variants[i].reason = Some("query count not trustworthy".into());
            }
        }
    }
    let winner = select(&variants, manifest.min_relative_gain);
    let document = serde_json::json!({
        "tool_version": env!("CARGO_PKG_VERSION"), "kind": "query_count",
        "decision": {"winner": variants[winner].id, "reason": if winner == 0 {"no qualifying query-count candidate"} else {"query-call reduction and row guard met"}},
        "min_relative_gain": manifest.min_relative_gain, "row_increase_tolerance": 0.10,
        "variants": variants, "scratch_cleaned": true,
        "isolation": if cfg!(target_os="macos") {"trusted test; Seatbelt writes limited to repo copy, loopback network limited to clone port"} else {"trusted test; no OS filesystem or network isolation; source-change detection only"}
    });
    workspace.write_document(
        report,
        &serde_json::to_vec_pretty(&document)
            .map_err(|e| Error::internal("query-count report", e))?,
    )?;
    crate::sql::check_interrupted()?;
    let code = if winner == 0 {
        &original
    } else {
        &manifest.candidates[winner - 1].code
    };
    std::io::stdout()
        .lock()
        .write_all(crate::stdout_code(code).as_bytes())
        .map_err(|e| Error::internal("cannot write stdout", e))?;
    Ok(())
}
fn counter_mismatch(base: &Counts, candidate: &Counts) -> bool {
    if candidate.calls >= base.calls || base.calls == 0 {
        return false;
    }
    let ratio = 2.0 * candidate.calls as f64 / base.calls as f64;
    let b = &base.database_counters;
    let c = &candidate.database_counters;
    c.transactions as f64 > b.transactions as f64 * ratio + 2.0
        && (c.tuples_returned as f64 + c.tuples_fetched as f64)
            > (b.tuples_returned as f64 + b.tuples_fetched as f64) * ratio + 2.0
}
fn select(variants: &[Variant], gain: f64) -> usize {
    let base = &variants[0];
    let mut winner = 0;
    if !base.passed || base.runs[0].counts.calls == 0 {
        return winner;
    }
    let baseline = base.runs[0].counts.calls;
    for (i, candidate) in variants.iter().enumerate().skip(1) {
        if candidate.passed
            && candidate.runs[0].counts.calls as f64 <= baseline as f64 * (1.0 - gain) + 1e-9
            && candidate
                .runs
                .iter()
                .zip(&base.runs)
                .all(|(c, b)| c.counts.rows as f64 <= b.counts.rows as f64 * 1.10 + 1e-9)
            && (winner == 0
                || candidate.runs[0].counts.calls < variants[winner].runs[0].counts.calls)
        {
            winner = i;
        }
    }
    winner
}
fn has_host_port(arg: &str) -> bool {
    arg.split(':')
        .skip(1)
        .any(|s| s.as_bytes().first().is_some_and(u8::is_ascii_digit))
}
fn repository_files(repo: &Path) -> Result<BTreeSet<PathBuf>, Error> {
    let output = Command::new("git")
        .args(["-C"])
        .arg(repo)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .map_err(|_| refuse("the repo copy fails"))?;
    if !output.status.success() {
        return Err(refuse("the repo copy fails"));
    }
    let mut files = BTreeSet::new();
    for raw in output.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let path =
            PathBuf::from(std::str::from_utf8(raw).map_err(|_| refuse("the repo copy fails"))?);
        if path.is_absolute()
            || path
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
        {
            return Err(refuse("the repo copy fails"));
        }
        // Git metadata is never copied even when a fixture accidentally tracks it.
        if path.components().any(|p| p.as_os_str() == ".git") {
            continue;
        }
        files.insert(path);
    }
    add_dependencies(repo, Path::new("node_modules"), &mut files)?;
    if files.len() > 100_000 {
        return Err(refuse("the repo copy fails"));
    }
    Ok(files)
}
fn add_dependencies(
    repo: &Path,
    relative: &Path,
    files: &mut BTreeSet<PathBuf>,
) -> Result<(), Error> {
    let path = repo.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(refuse("the repo copy fails")),
    };
    if metadata.file_type().is_symlink() {
        if internal_bin_link(repo, relative) {
            files.insert(relative.into());
            return Ok(());
        }
        return Err(refuse("the repo copy fails"));
    }
    if metadata.is_file() {
        files.insert(relative.into());
    } else if metadata.is_dir() {
        for entry in fs::read_dir(path).map_err(|_| refuse("the repo copy fails"))? {
            let entry = entry.map_err(|_| refuse("the repo copy fails"))?;
            if entry.file_name() != ".git" {
                add_dependencies(repo, &relative.join(entry.file_name()), files)?;
            }
            if files.len() > 100_000 {
                return Err(refuse("the repo copy fails"));
            }
        }
    } else {
        return Err(refuse("the repo copy fails"));
    }
    Ok(())
}
// Preserve npm executable links only when the relative target is a regular file
// inside the copied dependency tree. Directory/absolute/outside links refuse.
fn internal_bin_link(repo: &Path, relative: &Path) -> bool {
    if !relative.starts_with("node_modules/.bin") {
        return false;
    }
    let path = repo.join(relative);
    let Ok(target) = fs::read_link(&path) else {
        return false;
    };
    let mut depth = relative.parent().map_or(0, |p| p.components().count());
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => (),
            Component::ParentDir if depth > 1 => depth -= 1,
            _ => return false,
        }
    }
    target.is_relative()
        && fs::canonicalize(&path)
            .is_ok_and(|target| target.starts_with(repo.join("node_modules")) && target.is_file())
}
fn regular(repo: &Path, relative: &Path) -> Result<fs::Metadata, Error> {
    let mut path = repo.to_path_buf();
    for component in relative.components() {
        path.push(component);
        if fs::symlink_metadata(&path)
            .map_err(|_| refuse("the repo copy fails"))?
            .file_type()
            .is_symlink()
            && !(path == repo.join(relative) && internal_bin_link(repo, relative))
        {
            return Err(refuse("the repo copy fails"));
        }
    }
    let meta = fs::metadata(path).map_err(|_| refuse("the repo copy fails"))?;
    if !meta.is_file() {
        return Err(refuse("the repo copy fails"));
    }
    Ok(meta)
}
fn fingerprint(repo: &Path, files: &BTreeSet<PathBuf>) -> Result<Vec<u8>, Error> {
    let mut hash = Sha256::new();
    let mut size = 0;
    for relative in files {
        let meta = regular(repo, relative)?;
        size += meta.len();
        if size > 512 * 1024 * 1024 {
            return Err(refuse("the repo copy fails"));
        }
        hash.update(relative.to_string_lossy().as_bytes());
        hash.update(meta.len().to_be_bytes());
        if let Ok(target) = fs::read_link(repo.join(relative)) {
            hash.update(target.to_string_lossy().as_bytes());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            hash.update(meta.mode().to_be_bytes());
        }
        if let Ok(modified) = meta.modified() {
            hash.update(
                modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .to_be_bytes(),
            );
        }
        let mut file =
            fs::File::open(repo.join(relative)).map_err(|_| refuse("the repo copy fails"))?;
        let mut buf = [0; 65536];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|_| refuse("the repo copy fails"))?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
    }
    Ok(hash.finalize().to_vec())
}
fn copy_repo(
    repo: &Path,
    files: &BTreeSet<PathBuf>,
    root: &Path,
    index: usize,
    repeat: usize,
) -> Result<PathBuf, Error> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let copy = root.join(format!(
        "repo-copy-{}-{nonce}-{index}-{repeat}",
        std::process::id()
    ));
    fs::create_dir(&copy).map_err(|_| refuse("the repo copy fails"))?;
    for relative in files {
        regular(repo, relative)?;
        let dest = copy.join(relative);
        fs::create_dir_all(dest.parent().unwrap()).map_err(|_| refuse("the repo copy fails"))?;
        #[cfg(unix)]
        if let Ok(target) = fs::read_link(repo.join(relative)) {
            // regular() already verified a confined relative executable link.
            std::os::unix::fs::symlink(target, &dest).map_err(|_| refuse("the repo copy fails"))?;
            continue;
        }
        fs::copy(repo.join(relative), dest).map_err(|_| refuse("the repo copy fails"))?;
    }
    Ok(copy)
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        kill_group(&mut self.0);
    }
}
#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: the child owns a new process group; negative PID selects it.
        unsafe {
            kill(-pid, 9);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
fn execute(
    argv: &[String],
    copy: &Path,
    env: &str,
    url: &str,
    port: u16,
    timeout: u64,
) -> Result<(bool, Option<i32>, f64, Option<String>), Error> {
    let home = copy.join(".snail-home");
    let tmp = copy.join(".snail-tmp");
    fs::create_dir(&home)
        .and_then(|_| fs::create_dir(&tmp))
        .map_err(|_| refuse("the repo copy fails"))?;
    let mut command = if cfg!(target_os = "macos") {
        let profile = copy.join(".snail-test.sb");
        // Trusted tests may read their runtime/system tools, but cannot write
        // outside the copy or open non-clone network endpoints. Not the candidate
        // sandbox: npm/test subprocesses are explicitly permitted.
        let literal = |p: &Path| serde_json::to_string(&p.to_string_lossy()).unwrap();
        let rules = format!(
            "(version 1)(deny default)(allow process* sysctl-read mach-lookup file-read* signal)(allow file-write* (subpath {}))(allow file-write-data (literal \"/dev/null\"))(allow network-outbound (remote tcp \"localhost:{port}\"))",
            literal(copy)
        );
        fs::write(&profile, rules).map_err(|_| refuse("the repo copy fails"))?;
        // Validate the profile without running test code or any containment probe.
        if !Command::new("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&profile)
            .arg("/usr/bin/true")
            .env_clear()
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Err(Error::new(
                ExitCode::RuntimeUnavailable,
                "trusted-test Seatbelt profile unavailable",
            ));
        }
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-f").arg(profile).arg(&argv[0]);
        c
    } else {
        Command::new(&argv[0])
    };
    let out = fs::File::create(copy.join(".snail-test.stdout"))
        .map_err(|_| refuse("the repo copy fails"))?;
    let err = fs::File::create(copy.join(".snail-test.stderr"))
        .map_err(|_| refuse("the repo copy fails"))?;
    command
        .args(&argv[1..])
        .current_dir(copy)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env(env, url)
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(|_| refuse("the repo copy fails"))?)
        .stderr(err.try_clone().map_err(|_| refuse("the repo copy fails"))?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let started = Instant::now();
    let child = match command.spawn() {
        Ok(c) => c,
        Err(_) => {
            return Ok((
                false,
                None,
                0.0,
                Some("test command could not start".into()),
            ));
        }
    };
    let mut process = Process(child);
    loop {
        crate::sql::check_interrupted()?;
        if let Some(status) = process
            .0
            .try_wait()
            .map_err(|_| refuse("cannot wait for trusted test"))?
        {
            return Ok((
                status.success(),
                status.code(),
                started.elapsed().as_secs_f64() * 1000.0,
                if status.success() {
                    None
                } else {
                    Some("test exited nonzero".into())
                },
            ));
        }
        let reason = if started.elapsed() >= Duration::from_secs(timeout) {
            Some("test wall timeout; process group killed")
        } else if out.metadata().map_or(u64::MAX, |m| m.len())
            + err.metadata().map_or(u64::MAX, |m| m.len())
            > 2 * 1024 * 1024
        {
            Some("test output exceeded 2 MiB; process group killed")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Ok((
                false,
                None,
                started.elapsed().as_secs_f64() * 1000.0,
                Some(reason.into()),
            ));
        }
        std::thread::park_timeout(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn variant(id: &str, calls: u64, rows: u64, passed: bool) -> Variant {
        Variant {
            id: id.into(),
            passed,
            reason: None,
            runs: (0..2)
                .map(|_| Run {
                    passed,
                    exit_code: Some(0),
                    wall_ms: 1.0,
                    counts: Counts {
                        database_counters: DatabaseCounters::default(),
                        trustworthy: true,
                        calls,
                        rows,
                        distinct_statements: 1,
                        top_statements: vec![],
                    },
                    reason: None,
                })
                .collect(),
        }
    }
    #[test]
    fn independent_counters_reject_disproportionate_call_drops() {
        let mut base = variant("original", 10, 10, true);
        let mut candidate = variant("candidate", 2, 10, true);
        base.runs[0].counts.database_counters = DatabaseCounters {
            transactions: 11,
            tuples_returned: 100,
            tuples_fetched: 100,
        };
        candidate.runs[0].counts.database_counters = DatabaseCounters {
            transactions: 11,
            tuples_returned: 100,
            tuples_fetched: 100,
        };
        assert!(counter_mismatch(
            &base.runs[0].counts,
            &candidate.runs[0].counts
        ));
        candidate.runs[0].counts.database_counters.transactions = 3;
        assert!(
            !counter_mismatch(&base.runs[0].counts, &candidate.runs[0].counts),
            "legitimate batching may preserve tuple work"
        );
    }
    #[test]
    fn selection_counts_not_wall_time_and_keeps_manifest_ties() {
        let mut variants = vec![
            variant("original", 10, 10, true),
            variant("tie-first", 8, 11, true),
            variant("tie-second", 8, 10, true),
            variant("broken", 1, 1, false),
            variant("rows", 2, 12, true),
        ];
        assert_eq!(select(&variants, 0.20), 1);
        assert_eq!(select(&variants, 0.30), 0);
        variants[1].runs[0].wall_ms = 1e9;
        assert_eq!(select(&variants, 0.20), 1);
        variants[0].passed = false;
        assert_eq!(select(&variants, 0.20), 0);
    }
    #[test]
    #[cfg(unix)]
    fn dependency_executable_links_stay_in_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
        fs::create_dir_all(repo.join("node_modules/tool")).unwrap();
        let repo = fs::canonicalize(repo).unwrap();
        fs::write(repo.join("node_modules/tool/cli.cjs"), "module.exports=1;").unwrap();
        std::os::unix::fs::symlink("../tool/cli.cjs", repo.join("node_modules/.bin/tool")).unwrap();
        let relative = Path::new("node_modules/.bin/tool");
        assert!(internal_bin_link(&repo, relative));
        let files = BTreeSet::from([relative.into(), PathBuf::from("node_modules/tool/cli.cjs")]);
        let copy = copy_repo(&repo, &files, root.path(), 0, 0).unwrap();
        let copy = fs::canonicalize(copy).unwrap();
        assert!(
            fs::canonicalize(copy.join(relative))
                .unwrap()
                .starts_with(&copy)
        );
        fs::write(copy.join(relative), "module.exports=2;").unwrap();
        assert_eq!(
            fs::read_to_string(repo.join(relative)).unwrap(),
            "module.exports=1;"
        );
        fs::remove_file(repo.join(relative)).unwrap();
        // A link that leaves the dependency root and reenters it is not portable
        // to a new copy, even when its original target exists.
        std::os::unix::fs::symlink(
            "../../../repo/node_modules/tool/cli.cjs",
            repo.join(relative),
        )
        .unwrap();
        assert!(!internal_bin_link(&repo, relative));
    }
    #[test]
    fn command_and_environment_contracts() {
        assert!(has_host_port("--host=localhost:5432"));
        assert!(has_host_port("[::1]:5432"));
        assert!(!has_host_port("test:unit"));
    }
}
