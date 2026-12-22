//! Owned SQLite worker bootstrap. Database access requires a separate OS token.
use super::snapshot::{SnapshotDescriptor, WorkerSnapshot};
use crate::error::{Error, ExitCode};
use std::ffi::OsStr;
use std::io::{BufRead, Read, Write};
use std::marker::PhantomData;
use std::rc::Rc;

mod execution;
pub(crate) mod session;
use execution::{Execution, execute};
pub(crate) use session::SessionPlan;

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
    inspection_sql: Option<String>,
    execution: Option<Execution>,
    #[serde(default)]
    session: Option<SessionPlan>,
}

/// Parent-side bootstrap for a persistent session. The launch record must be
/// written after spawn, when the actual child PID is known.
pub(crate) fn session_bootstrap(
    child_pid: u32,
    snapshot: &SnapshotDescriptor,
    cpu_seconds: u64,
    session: &SessionPlan,
) -> Result<Vec<u8>, Error> {
    let record = Bootstrap {
        launch: LaunchIdentity {
            child_pid,
            parent_pid: std::process::id(),
        },
        snapshot: snapshot.clone(),
        cpu_seconds,
        inspection_sql: None,
        execution: None,
        session: Some(session.clone()),
    };
    let mut bytes = serde_json::to_vec(&record)
        .map_err(|_| Error::internal("encode SQLite bootstrap", "serialization failed"))?;
    if bytes.len() >= FRAME_BYTES {
        return Err(Error::new(
            ExitCode::Unsupported,
            "SQLite worker bootstrap exceeds 8 MiB",
        ));
    }
    bytes.push(b'\n');
    Ok(bytes)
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
    if plan
        .inspection_sql
        .as_ref()
        .is_some_and(|sql| sql.is_empty() || sql.len() > super::resources::MAX_SQL_BYTES as usize)
    {
        return Err(Error::invalid("invalid SQLite inspection SQL"));
    }
    if [
        plan.inspection_sql.is_some(),
        plan.execution.is_some(),
        plan.session.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count()
        > 1
    {
        return Err(Error::invalid(
            "SQLite worker operations are mutually exclusive",
        ));
    }
    if let Some(execution) = &plan.execution {
        execution.validate()?;
    }
    if let Some(session) = &plan.session {
        session.validate()?;
    }
    Ok(plan)
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Inspection {
    library_version: String,
    snapshot_digest: [u8; 32],
    snapshot_bytes: u64,
    page_size: u64,
    page_count: u64,
    logical_bytes: u64,
    table: String,
    ordered: bool,
    total_order: bool,
    cache_kib: i32,
    mmap_bytes: i64,
    hard_heap_bytes: i64,
    defensive: bool,
    trusted_schema: bool,
    extensions_enabled: bool,
}

fn inspect<'a>(
    ready: &'a super::boundary::Ready<'a>,
    role: &WorkerRole,
    sql: &str,
) -> Result<Inspection, Error> {
    let connection = super::connection::Connection::open(ready).map_err(unavailable)?;
    let result = (|| {
        role.recheck()?;
        let catalog = connection.catalog().map_err(unavailable)?;
        let (page_size, page_count, logical_bytes) = catalog.page_layout().map_err(unavailable)?;
        let schema = super::admission::verified_schema(catalog).map_err(unsupported)?;
        let stamp = ready.snapshot().revalidated_stamp().map_err(unsupported)?;
        if !schema.matches_image(&stamp) {
            return Err(unsupported("SQLite schema image changed"));
        }
        let facts = super::admission::analyze(sql, &schema).map_err(unsupported)?;
        if !facts.matches(sql, &schema) {
            return Err(unsupported("SQLite statement admission changed"));
        }
        let setup = connection
            .setup_identity()
            .ok_or_else(|| unavailable("SQLite setup identity unavailable"))?;
        role.recheck()?;
        Ok(Inspection {
            library_version: setup.runtime.version.clone(),
            snapshot_digest: stamp.digest,
            snapshot_bytes: stamp.bytes,
            page_size,
            page_count,
            logical_bytes,
            table: facts.table_name().to_owned(),
            ordered: facts.ordered(),
            total_order: facts.total_order(),
            cache_kib: setup.cache_kib,
            mmap_bytes: setup.mmap_bytes,
            hard_heap_bytes: setup.hard_heap_bytes,
            defensive: setup.defensive,
            trusted_schema: setup.trusted_schema,
            extensions_enabled: setup.extensions_enabled,
        })
    })();
    connection.close().map_err(unavailable)?;
    role.recheck()?;
    result
}

fn run() -> Result<(), Error> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let plan = read_bootstrap(&mut input)?;
    if plan.session.is_some() {
        // Startup refusals reach the parent as one structured record, the
        // same shape as other execution workers, unless ready was already sent.
        return run_plan(plan, &mut input).inspect_err(|error| {
            if !session::READY_SENT.load(std::sync::atomic::Ordering::SeqCst) {
                let kind = match error.code {
                    ExitCode::RuntimeUnavailable => "unavailable",
                    ExitCode::InvalidManifest => "invalid",
                    _ => "unsupported",
                };
                let _ = session::emit(&serde_json::json!({kind: true, "error": error.message}));
            }
        });
    }
    run_plan(plan, &mut input)
}

fn run_plan(plan: Bootstrap, input: &mut impl BufRead) -> Result<(), Error> {
    let role = enter(plan.launch)?;
    let snapshot = WorkerSnapshot::open_verified(&plan.snapshot).map_err(unsupported)?;
    let ready = super::boundary::install_worker(&role, &snapshot, plan.cpu_seconds)?;
    if let Some(session) = &plan.session {
        return session::serve(&ready, &role, session, input);
    }
    let mut bytes = if let Some(sql) = plan.inspection_sql {
        serde_json::to_vec(&inspect(&ready, &role, &sql)?)
    } else if let Some(request) = plan.execution {
        serde_json::to_vec(&execute(&ready, &role, &request)?)
    } else {
        return Err(unavailable("SQLite execution is not available"));
    }
    .map_err(|_| unavailable("cannot encode SQLite worker reply"))?;
    if bytes.len() >= FRAME_BYTES {
        return Err(unavailable("SQLite worker reply exceeds frame limit"));
    }
    bytes.push(b'\n');
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    output
        .write_all(&bytes)
        .and_then(|_| output.flush())
        .map_err(|_| unavailable("cannot write SQLite worker reply"))?;
    Ok(())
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

#[cfg(all(test, target_os = "macos"))]
mod owned_inspection_contracts {
    use super::*;
    use crate::sqlite::{snapshot::OwnedSnapshot, source::SourceIdentity};
    use std::ffi::CString;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    fn fixture(path: &Path) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut database = std::ptr::null_mut();
        assert_eq!(
            unsafe { libsqlite3_sys::sqlite3_open(path.as_ptr(), &mut database) },
            libsqlite3_sys::SQLITE_OK
        );
        let sql = c"CREATE TABLE records(id INTEGER NOT NULL PRIMARY KEY, seq INTEGER NOT NULL, label TEXT NOT NULL COLLATE BINARY); CREATE UNIQUE INDEX records_key ON records(id,seq); INSERT INTO records VALUES(1,3,'one'),(2,4,'two'); CREATE TABLE nullable_keys(id INTEGER UNIQUE); INSERT INTO nullable_keys VALUES(NULL),(NULL); CREATE TABLE partial_keys(id INTEGER NOT NULL, active INTEGER NOT NULL); CREATE UNIQUE INDEX partial_key ON partial_keys(id) WHERE active=1; INSERT INTO partial_keys VALUES(1,0),(1,0); CREATE TABLE typed_values(id INTEGER NOT NULL PRIMARY KEY, whole INTEGER, fraction REAL, text TEXT COLLATE BINARY, bytes BLOB); INSERT INTO typed_values VALUES(1,9223372036854775807,1.5,CAST(x'610062' AS TEXT),x'00ff'),(2,-9223372036854775808,2.25,CAST(x'80ff00' AS TEXT),x'01'),(3,0,NULL,'',x''),(4,NULL,NULL,NULL,NULL),(5,NULL,NULL,NULL,NULL);";
        let result = unsafe {
            libsqlite3_sys::sqlite3_exec(
                database,
                sql.as_ptr(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        let close = unsafe { libsqlite3_sys::sqlite3_close(database) };
        assert_eq!(result, libsqlite3_sys::SQLITE_OK);
        assert_eq!(close, libsqlite3_sys::SQLITE_OK);
    }

    fn request(snapshot: &OwnedSnapshot, operation: serde_json::Value) -> Output {
        let executable = std::env::var_os("SNAIL_TEST_SQLITE_WORKER_BINARY")
            .expect("build and select the exact CLI artifact for SQLite worker contracts");
        assert!(Path::new(&executable).is_absolute());
        let started = Instant::now();
        let mut child = Command::new(executable)
            .arg("--_sqlite-worker")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let mut record = serde_json::json!({
            "launch": {"child_pid": child.id(), "parent_pid": std::process::id()},
            "snapshot": snapshot.worker_descriptor().unwrap(), "cpu_seconds": 2,
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(operation.as_object().unwrap().clone());
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        assert!(bytes.len() <= FRAME_BYTES);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let join = scope.spawn(move || {
                let write = child.stdin.take().unwrap().write_all(&bytes);
                let output = child.wait_with_output();
                send.send((write, output)).unwrap();
            });
            let remaining = Duration::from_secs(2).saturating_sub(started.elapsed());
            let result = receive.recv_timeout(remaining);
            if result.is_err() {
                // This PID remains owned and unreaped in the collecting thread.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                let _ = receive.recv_timeout(Duration::from_secs(2));
                join.join().unwrap();
                panic!("SQLite owned-worker inspection exceeded its parent wall deadline");
            }
            let (write, output) = result.unwrap();
            join.join().unwrap();
            write.unwrap();
            let output = output.unwrap();
            assert!(output.stdout.len() <= FRAME_BYTES);
            assert!(output.stderr.len() <= 64 * 1024);
            output
        })
    }

    fn inspect(snapshot: &OwnedSnapshot, sql: &str) -> Output {
        request(snapshot, serde_json::json!({"inspection_sql": sql}))
    }

    fn owned_fixture() -> (tempfile::TempDir, SourceIdentity, OwnedSnapshot) {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("template.db");
        let work = directory.path().join("work");
        std::fs::create_dir(&work).unwrap();
        fixture(&input);
        let source = SourceIdentity::capture(&input).unwrap();
        let snapshot = OwnedSnapshot::create(&source, &work, &[input]).unwrap();
        (directory, source, snapshot)
    }

    fn typed_rows() -> crate::sqlite::result::ResultSet {
        use crate::sqlite::result::Cell::*;
        crate::sqlite::result::ResultSet {
            columns: ["id", "whole", "fraction", "text", "bytes"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rows: vec![
                vec![
                    Integer(1),
                    Integer(i64::MAX),
                    Real(1.5),
                    Text(b"a\0b".to_vec()),
                    Blob(vec![0, 255]),
                ],
                vec![
                    Integer(2),
                    Integer(i64::MIN),
                    Real(2.25),
                    Text(vec![128, 255, 0]),
                    Blob(vec![1]),
                ],
                vec![Integer(3), Integer(0), Null, Text(vec![]), Blob(vec![])],
                vec![Integer(4), Null, Null, Null, Null],
                vec![Integer(5), Null, Null, Null, Null],
            ],
        }
    }
    fn execution_reply(
        output: Output,
        source: &SourceIdentity,
        ordered: bool,
        expected: &[crate::sqlite::result::ResultSet],
    ) -> serde_json::Value {
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["snapshot_digest"], serde_json::json!(source.digest));
        assert_eq!(reply["ordered"], ordered);
        let outcomes = reply["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), expected.len());
        let mut sum = 0u64;
        for (actual, expected) in outcomes.iter().zip(expected) {
            assert_eq!(
                actual["fingerprint"],
                serde_json::json!(expected.fingerprint(ordered).unwrap())
            );
            let elapsed = actual["body_ns"].as_u64().unwrap();
            assert!(
                elapsed > 0
                    && elapsed <= crate::sqlite::resources::STATEMENT_TIMEOUT_MS * 1_000_000
            );
            sum = sum.checked_add(elapsed).unwrap();
        }
        assert!(sum <= reply["total_ns"].as_u64().unwrap());
        reply
    }

    #[test]
    fn owned_worker_executes_typed_rows_and_fresh_rebinding_in_one_read_transaction() {
        let (_directory, source, snapshot) = owned_fixture();
        let parameters = serde_json::json!([
            {"type":"nullable","items":{"type":"integer"}},
            {"type":"nullable","items":{"type":"real"}},
            {"type":"nullable","items":{"type":"text"}},
            {"type":"nullable","items":{"type":"blob"}}
        ]);
        let cases = serde_json::json!([
            [null, null, null, null],
            [9223372036854775806_i64, 1.5, "a\u{0}b", [0, 255]],
            [null, 2.25, null, null],
            [null, null, "", null],
            [null, null, null, []],
            [null, null, null, null]
        ]);
        let sql = "SELECT id, whole, fraction, text, bytes FROM typed_values WHERE (?1 IS NULL OR whole >= ?1) AND (?2 IS NULL OR fraction = ?2) AND (?3 IS NULL OR text = ?3) AND (?4 IS NULL OR bytes = ?4) ORDER BY id";
        let output = request(
            &snapshot,
            serde_json::json!({"execution":{"sql":sql,"parameters":parameters,"cases":cases,"ordered":true}}),
        );
        let all = typed_rows();
        let one = |index: usize| crate::sqlite::result::ResultSet {
            columns: all.columns.clone(),
            rows: vec![all.rows[index].clone()],
        };
        let expected = [all.clone(), one(0), one(1), one(2), one(2), all.clone()];
        execution_reply(output, &source, true, &expected);
        source.validate().unwrap();
        snapshot.validate().unwrap();
        snapshot.cleanup().unwrap();
    }

    #[test]
    fn owned_worker_executes_duplicate_preserving_unordered_outcomes() {
        let (_directory, source, snapshot) = owned_fixture();
        let all = typed_rows();
        let expected = crate::sqlite::result::ResultSet {
            columns: all.columns[1..].to_vec(),
            rows: all.rows.iter().map(|row| row[1..].to_vec()).collect(),
        };
        let run = |sql| {
            request(
                &snapshot,
                serde_json::json!({"execution":{"sql":sql,"parameters":[],"cases":[[]],"ordered":false}}),
            )
        };
        let reply = execution_reply(
            run("SELECT whole, fraction, text, bytes FROM typed_values"),
            &source,
            false,
            std::slice::from_ref(&expected),
        );
        let wrong = run("SELECT whole, fraction, text, bytes FROM typed_values WHERE id <> 5");
        assert_eq!(
            wrong.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&wrong.stderr)
        );
        assert!(wrong.stderr.is_empty());
        let wrong: serde_json::Value = serde_json::from_slice(&wrong.stdout).unwrap();
        assert_ne!(
            reply["outcomes"][0]["fingerprint"],
            wrong["outcomes"][0]["fingerprint"]
        );
        let fewer = crate::sqlite::result::ResultSet {
            columns: expected.columns.clone(),
            rows: expected.rows[..4].to_vec(),
        };
        assert_eq!(
            wrong["outcomes"][0]["fingerprint"],
            serde_json::json!(fewer.fingerprint(false).unwrap())
        );
        source.validate().unwrap();
        snapshot.validate().unwrap();
        snapshot.cleanup().unwrap();
    }

    #[test]
    fn owned_worker_reports_fixed_template_page_layout_and_cache_budget() {
        let (_directory, source, snapshot) = owned_fixture();
        let mut header = [0u8; 18];
        std::fs::File::open(snapshot.path())
            .unwrap()
            .read_exact(&mut header)
            .unwrap();
        let encoded = u16::from_be_bytes([header[16], header[17]]);
        let page_size = if encoded == 1 {
            65_536
        } else {
            u64::from(encoded)
        };
        assert!((512..=65_536).contains(&page_size) && page_size.is_power_of_two());
        let physical = std::fs::metadata(snapshot.path()).unwrap().len();
        assert_eq!(physical % page_size, 0);
        let output = inspect(&snapshot, "SELECT id FROM records ORDER BY id");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["page_size"], page_size);
        assert_eq!(reply["page_count"], physical / page_size);
        assert_eq!(reply["logical_bytes"], physical);
        assert_eq!(reply["snapshot_bytes"], physical);
        assert_eq!(reply["cache_kib"], 1024);
        assert_eq!(reply["mmap_bytes"], 0);
        source.validate().unwrap();
        snapshot.validate().unwrap();
        snapshot.cleanup().unwrap();
    }

    #[test]
    fn owned_worker_inspects_actual_readonly_schema_after_full_integrity_check() {
        let (_directory, source, snapshot) = owned_fixture();
        let output = inspect(&snapshot, "SELECT id, seq FROM records ORDER BY id, seq");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["library_version"], "3.55.0");
        assert_eq!(reply["snapshot_digest"], serde_json::json!(source.digest));
        assert_eq!(
            reply["snapshot_bytes"],
            std::fs::metadata(snapshot.path()).unwrap().len()
        );
        assert_eq!(reply["table"], "records");
        assert_eq!(reply["ordered"], true);
        assert_eq!(reply["total_order"], true);
        assert_eq!(reply["cache_kib"], 1024);
        assert_eq!(reply["mmap_bytes"], 0);
        let heap = reply["hard_heap_bytes"].as_i64().unwrap();
        assert!(heap > 0 && heap <= crate::sqlite::resources::MAX_HEAP_BYTES);
        assert_eq!(reply["defensive"], true);
        assert_eq!(reply["trusted_schema"], false);
        assert_eq!(reply["extensions_enabled"], false);
        source.validate().unwrap();
        snapshot.validate().unwrap();
        snapshot.cleanup().unwrap();
    }

    #[test]
    fn owned_worker_does_not_promote_nullable_or_partial_keys_to_total_order() {
        let (_directory, source, snapshot) = owned_fixture();
        for sql in [
            "SELECT id FROM nullable_keys ORDER BY id",
            "SELECT id FROM partial_keys ORDER BY id",
        ] {
            let output = inspect(&snapshot, sql);
            assert_eq!(
                output.status.code(),
                Some(4),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8(output.stderr)
                    .unwrap()
                    .contains("ORDER BY ties are not proven absent")
            );
            source.validate().unwrap();
            snapshot.validate().unwrap();
        }
        snapshot.cleanup().unwrap();
    }
}
