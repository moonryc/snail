//! SQLite execution contracts: owned read-only workers over a private template
//! snapshot, the shared scheduler, typed comparison and statement admission.
//! Correctness and identity only; no containment probes.
#![cfg(target_os = "macos")]
use serde_json::{Value, json};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;

static EXECUTION: Mutex<()> = Mutex::new(());

#[path = "support/timing_trace.rs"]
mod timing_trace;

const ORIGINAL: &str = "SELECT id, label FROM items WHERE code + 0 = ?";
const INDEXED: &str = "SELECT id, label FROM items WHERE code = ?";

/// 20,000 rows; `code` repeats every 1,000 ids and has its own index, so an
/// equality on `code + 0` scans while `code = ?` can seek.
fn template(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut database = std::ptr::null_mut();
    assert_eq!(
        unsafe { libsqlite3_sys::sqlite3_open(name.as_ptr(), &mut database) },
        libsqlite3_sys::SQLITE_OK
    );
    let sql = c"CREATE TABLE items(id INTEGER NOT NULL PRIMARY KEY, code INTEGER NOT NULL, label TEXT NOT NULL COLLATE BINARY); CREATE INDEX items_code ON items(code); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) INSERT INTO items SELECT i, i % 1000, 'item-' || i FROM n;";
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

struct Run {
    output: Output,
    report: Value,
    root: tempfile::TempDir,
}

fn run_with(mode: &str, manifest: Value, prepare: impl FnOnce(&Path)) -> Run {
    run_with_flags(mode, manifest, &[], prepare)
}

fn run_with_flags(mode: &str, manifest: Value, flags: &[&str], prepare: impl FnOnce(&Path)) -> Run {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    template(&root.path().join("template.db"));
    prepare(root.path());
    let file = root.path().join("manifest.json");
    std::fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--mode", mode, "--manifest"])
        .arg(&file)
        .arg("--workdir")
        .arg(root.path().join("run"))
        .args(flags)
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    let report = std::fs::read(root.path().join("run/report.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    // The private snapshot never outlives the run, on success or refusal.
    if let Ok(entries) = std::fs::read_dir(root.path().join("run")) {
        for entry in entries.flatten() {
            assert!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".snail-sqlite-"),
                "snapshot left behind: {:?}",
                entry.file_name()
            );
        }
    }
    Run {
        output,
        report,
        root,
    }
}

fn manifest(original: &str, candidates: &[(&str, &str)]) -> Value {
    json!({
        "version": 1, "language": "sqlite",
        "sqlite": {"template": "template.db", "parameters": [{"type": "integer"}]},
        "original": {"code": original},
        "candidates": candidates.iter().map(|(id, code)| json!({"id": id, "code": code, "source": "agent"})).collect::<Vec<_>>(),
        "inputs": {"cases": [{"args": [7]}, {"args": [999]}], "seed": 11}
    })
}

fn candidate<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["id"] == id)
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn index_seek_wins_on_generated_and_workload_sets_of_one_fixed_template() {
    let mut manifest = manifest(ORIGINAL, &[("indexed", INDEXED)]);
    manifest["workload"] =
        json!([{"name": "recorded", "cases": [{"args": [3]}, {"args": [500]}, {"args": [-1]}]}]);
    let run = run_with("precise", manifest, |_| ());
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    let report = &run.report;
    assert_eq!(report["decision"]["winner"], "indexed", "{report:#}");
    assert_eq!(String::from_utf8_lossy(&run.output.stdout).trim(), INDEXED);
    let sets = report["input_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 2, "{report:#}");
    for set in sets {
        assert_eq!(set["decision"]["winner"], "indexed", "{set:#}");
    }
    let sqlite = &report["sqlite"];
    assert_eq!(sqlite["library_version"], "3.55.0");
    assert_eq!(sqlite["snapshot_cleanup"], "removed");
    let template = std::fs::read(run.root.path().join("template.db")).unwrap();
    use sha2::Digest;
    let digest: String = sha2::Sha256::digest(&template)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(sqlite["template_sha256"], digest);
    let connection = &sqlite["connection"];
    assert_eq!(connection["snapshot_sha256"], digest);
    assert_eq!(connection["file_bytes"], template.len());
    let page = connection["page_size"].as_u64().unwrap();
    assert_eq!(connection["page_count"], template.len() as u64 / page);
    assert_eq!(connection["cache_kib"], 1024);
    assert_eq!(connection["mmap_bytes"], 0);
    assert_eq!(connection["defensive"], true);
    assert_eq!(connection["extensions_enabled"], false);
    assert_eq!(connection["comparison"], "row multiset");
    assert_eq!(report["verdict_basis"], "unscaled");
    assert!(
        report["verdict_note"]
            .as_str()
            .unwrap()
            .contains("fixed SQLite template")
    );
    let winner = &candidate(report, "indexed")["measurements"];
    assert_eq!(winner["post_timing_checks_passed"], true);
    assert!(winner["timed_calls_checked"].as_u64().unwrap() > 0);
    for clock in ["timings_per_size", "parent_wall_timings_per_size"] {
        let original = report["original_measurements"][clock][0]["median_us"]
            .as_f64()
            .unwrap();
        let indexed = winner[clock][0]["median_us"].as_f64().unwrap();
        assert!(indexed * 2.0 < original, "{clock}: {indexed} vs {original}");
        assert!(winner[clock][0]["samples"].as_u64().unwrap() >= 3);
    }
}

#[test]
fn sqlite_timed_requests_match_with_cache_enabled() {
    let run = run_with_flags(
        "quick",
        manifest(INDEXED, &[("copy", INDEXED)]),
        &["--cache-timings", "--timing-trace"],
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    let report = &run.report;
    let copy = candidate(report, "copy");
    assert_eq!(report["decision"]["winner"], "original", "{report}");
    assert_eq!(
        copy["not_selected_reason"], "same executable source as original",
        "{report}"
    );
    for measurements in [&report["original_measurements"], &copy["measurements"]] {
        assert_eq!(measurements["from_cache"], false, "{report}");
        assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
        assert_eq!(measurements["samples_per_size"], json!([3]), "{report}");
    }
    let original = timing_trace::actor(report, "primary", None, 0);
    let copy = timing_trace::actor(report, "primary", None, 1);
    let batches = timing_trace::assert_measured_pair(original, copy, true);
    let oracle = timing_trace::actor(report, "oracle", None, 0);
    assert_eq!(timing_trace::count(oracle, "oracle"), batches, "{oracle}");
}

#[test]
fn wrong_writing_and_unproven_candidates_fail_alone() {
    let run = run_with(
        "quick",
        manifest(
            INDEXED,
            &[
                // Equal on the explicit positive cases, wrong for negatives.
                (
                    "mirrored",
                    "SELECT id, label FROM items WHERE code = ?1 OR code = 0 - ?1",
                ),
                ("writes", "DELETE FROM items WHERE code = ?"),
                (
                    "unordered_limit",
                    "SELECT id, label FROM items WHERE code = ? LIMIT 1",
                ),
                (
                    "renamed",
                    "SELECT id, label AS name FROM items WHERE code = ?",
                ),
            ],
        ),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    let report = &run.report;
    assert_eq!(report["decision"]["winner"], "original", "{report:#}");
    let mirrored = candidate(report, "mirrored");
    assert_eq!(mirrored["status"], "failed");
    assert_eq!(
        mirrored["reason"],
        "output/error/mock-call mismatch (including aliasing)"
    );
    let failures = mirrored["measurements"]["edge_cases_failed"].to_string();
    assert!(failures.contains("$.rows.length"), "{failures}");
    assert!(!failures.contains("explicit:"), "{failures}");
    for (id, reason) in [
        ("writes", "expected exactly one SQLite SELECT"),
        ("unordered_limit", "LIMIT"),
    ] {
        let refused = candidate(report, id);
        assert_eq!(refused["status"], "failed", "{refused:#}");
        let text = refused["reason"].as_str().unwrap();
        assert!(
            text.starts_with("SQLite admission:") && text.contains(reason),
            "{id}: {text}"
        );
    }
    let renamed = candidate(report, "renamed");
    assert_eq!(renamed["status"], "failed", "{renamed:#}");
    // The template was never written through.
    let fresh = tempfile::tempdir().unwrap();
    template(&fresh.path().join("fresh.db"));
    assert_eq!(
        std::fs::read(run.root.path().join("template.db")).unwrap(),
        std::fs::read(fresh.path().join("fresh.db")).unwrap()
    );
}

#[test]
fn the_original_order_decides_the_comparison() {
    let ordered = "SELECT id, label FROM items WHERE code = ? ORDER BY id";
    let run = run_with(
        "quick",
        manifest(
            ordered,
            &[
                ("unordered", INDEXED),
                (
                    "descending",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id DESC",
                ),
            ],
        ),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    let report = &run.report;
    assert_eq!(
        report["sqlite"]["connection"]["comparison"],
        "ordered rows (total ORDER BY proven)"
    );
    let unordered = candidate(report, "unordered");
    assert_eq!(unordered["status"], "failed");
    assert!(
        unordered["reason"]
            .as_str()
            .unwrap()
            .contains("must prove the same row order")
    );
    let descending = candidate(report, "descending");
    assert_eq!(descending["status"], "failed");
    assert_eq!(
        descending["reason"],
        "output/error/mock-call mismatch (including aliasing)"
    );

    // An unordered original compares row multisets, whatever order a
    // candidate happens to produce.
    let run = run_with(
        "quick",
        manifest(
            INDEXED,
            &[(
                "descending",
                "SELECT id, label FROM items WHERE code = ? ORDER BY id DESC",
            )],
        ),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    let descending = candidate(&run.report, "descending");
    assert_ne!(descending["status"], "failed", "{descending:#}");
    assert_eq!(
        descending["measurements"]["edge_cases_passed"],
        run.report["original_measurements"]["edge_cases_passed"]
    );
}

#[test]
fn a_candidate_cannot_change_the_original_row_bound() {
    // Every code has exactly 20 rows in this template, so an added LIMIT 20
    // returns the same rows here and fewer rows on larger data.
    let ordered = "SELECT id, label FROM items WHERE code + 0 = ? ORDER BY id";
    let run = run_with(
        "quick",
        manifest(
            ordered,
            &[
                (
                    "added_limit",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id LIMIT 20",
                ),
                (
                    "added_offset",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id LIMIT 20 OFFSET 0",
                ),
                (
                    "same_bound",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id",
                ),
            ],
        ),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    for id in ["added_limit", "added_offset"] {
        let refused = candidate(&run.report, id);
        assert_eq!(refused["status"], "failed", "{refused:#}");
        assert!(
            refused["reason"]
                .as_str()
                .unwrap()
                .contains("LIMIT/OFFSET must match the original's exactly"),
            "{refused:#}"
        );
    }
    assert_ne!(candidate(&run.report, "same_bound")["status"], "failed");

    // The original's own bound is kept, not removed or changed.
    let bounded = "SELECT id, label FROM items WHERE code + 0 = ? ORDER BY id LIMIT 5";
    let run = run_with(
        "quick",
        manifest(
            bounded,
            &[
                (
                    "kept",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id LIMIT 5",
                ),
                (
                    "removed",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id",
                ),
                (
                    "changed",
                    "SELECT id, label FROM items WHERE code = ? ORDER BY id LIMIT 6",
                ),
            ],
        ),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", stderr(&run.output));
    assert_ne!(candidate(&run.report, "kept")["status"], "failed");
    for id in ["removed", "changed"] {
        assert_eq!(candidate(&run.report, id)["status"], "failed", "{id}");
    }
}

#[test]
fn refused_originals_and_templates_exit_without_measuring() {
    let run = run_with(
        "quick",
        manifest("DELETE FROM items WHERE code = ?", &[("same", INDEXED)]),
        |_| (),
    );
    assert_eq!(run.output.status.code(), Some(4), "{}", stderr(&run.output));
    assert!(stderr(&run.output).contains("original SQL"));
    assert!(run.output.stdout.is_empty());

    let run = run_with("quick", manifest(INDEXED, &[("same", INDEXED)]), |root| {
        std::fs::write(root.join("template.db-wal"), b"").unwrap();
    });
    assert_eq!(run.output.status.code(), Some(3), "{}", stderr(&run.output));
    assert!(stderr(&run.output).contains("SQLite template"));
    assert!(run.root.path().join("template.db-wal").exists());

    // A valid header over zeroed pages is an invalid template, not missing
    // runtime support.
    let run = run_with("quick", manifest(INDEXED, &[("same", INDEXED)]), |root| {
        let path = root.join("template.db");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(4096);
        bytes.extend(std::iter::repeat_n(0u8, 8192));
        std::fs::write(&path, bytes).unwrap();
    });
    assert_eq!(run.output.status.code(), Some(3), "{}", stderr(&run.output));
    assert!(stderr(&run.output).contains("SQLite template is not a valid database"));

    let mut missing = manifest(INDEXED, &[("same", INDEXED)]);
    missing["sqlite"]["template"] = json!("absent.db");
    let run = run_with("quick", missing, |_| ());
    assert_eq!(run.output.status.code(), Some(3), "{}", stderr(&run.output));
}
