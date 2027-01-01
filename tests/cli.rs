#![cfg(target_os = "macos")]
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

static EVALUATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

const EMPTY: &str = include_str!("fixtures/empty.json");
const FULL: &str = include_str!("fixtures/full.json");

fn run(cwd: &Path, args: &[&str], input: &str) -> Output {
    let _serial = EVALUATION.lock().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_snail"));
    if !args.contains(&"--mode") {
        command.args(["--mode", "quick"]);
    }
    let mut child = command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Usage/help paths may close stdin without reading it.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn assert_error(output: &Output, code: i32, fragment: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains(fragment), "{stderr}");
}

fn entries(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn missing_workdir_has_own_usage_error_and_no_writes() {
    let parent = tempfile::tempdir().unwrap();
    let before = entries(parent.path());
    assert_error(&run(parent.path(), &[], EMPTY), 2, "--workdir");
    assert_eq!(before, entries(parent.path()));
}

#[test]
fn malformed_manifests_have_fixed_codes_and_no_stdout() {
    for (fixture, code, fragment) in [
        (include_str!("fixtures/bad.json"), 3, "invalid JSON"),
        (
            include_str!("fixtures/unknown-field.json"),
            3,
            "unknown field",
        ),
        (
            include_str!("fixtures/duplicate-ids.json"),
            3,
            "duplicate candidate id",
        ),
        (include_str!("fixtures/jsx.json"), 4, "not supported in v1"),
    ] {
        let parent = tempfile::tempdir().unwrap();
        assert_error(
            &run(parent.path(), &["--workdir", "work"], fixture),
            code,
            fragment,
        );
        assert!(entries(&parent.path().join("work")).is_empty());
    }
}

#[test]
fn unknown_language_and_candidate_ui_are_unsupported() {
    let parent = tempfile::tempdir().unwrap();
    let mut manifest: Value = serde_json::from_str(FULL).unwrap();
    manifest["language"] = json!("other");
    assert_error(
        &run(parent.path(), &["--workdir", "work"], &manifest.to_string()),
        4,
        "language not supported",
    );
    manifest["language"] = json!("ts");
    manifest["candidates"][0]["code"] = json!("function sum() { return <span/>; }");
    assert_error(
        &run(parent.path(), &["--workdir", "work"], &manifest.to_string()),
        4,
        "UI code is not supported",
    );
}

#[test]
fn empty_candidates_emit_only_original_and_report_inside_workdir() {
    let parent = tempfile::tempdir().unwrap();
    fs::write(parent.path().join("sentinel"), "unchanged").unwrap();
    let output = run(parent.path(), &["--workdir", "work"], EMPTY);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        output.stderr,
        b"snail: verdict_basis=scaled, scaled_path=[0]\n"
    );
    let input: Value = serde_json::from_str(EMPTY).unwrap();
    assert_eq!(
        output.stdout,
        format!("{}\n", input["original"]["code"].as_str().unwrap()).as_bytes()
    );
    assert_eq!(entries(parent.path()), ["sentinel", "work"]);
    assert_eq!(
        entries(&parent.path().join("work")),
        ["cache", "report.json"]
    );
    assert_eq!(
        fs::read_to_string(parent.path().join("sentinel")).unwrap(),
        "unchanged"
    );
    let report: Value =
        serde_json::from_slice(&fs::read(parent.path().join("work/report.json")).unwrap()).unwrap();
    assert_eq!(report["timing_method"], "symmetric-2");
    assert_eq!(
        report["decision"],
        json!({"winner":"original", "reason":"no_candidates"})
    );
    assert_eq!(report["tool_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["mode"], "quick");
    assert_eq!(report["manifest_hash"].as_str().unwrap().len(), 64);
    assert_eq!(
        report["original_measurements"]["timings_per_size"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        report["original_measurements"]["edge_cases_passed"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn quick_wrong_candidate_has_deterministic_stdout_and_real_measurements() {
    let parent = tempfile::tempdir().unwrap();
    let mut manifest: Value = serde_json::from_str(FULL).unwrap();
    manifest["candidates"][0]["code"] = json!("function sum(xs) { return 42; }");
    manifest["inputs"]["generated_sizes"] = json!([10, 50, 100]);
    let input = manifest.to_string();
    let first = run(
        parent.path(),
        &["--workdir", "work", "--mode", "quick"],
        &input,
    );
    let second = run(
        parent.path(),
        &["--workdir", "work", "--mode", "quick"],
        &input,
    );
    assert!(
        first.status.success() && second.status.success(),
        "{first:?} {second:?}"
    );
    assert_eq!(first.stdout, second.stdout);
    let report: Value =
        serde_json::from_slice(&fs::read(parent.path().join("work/report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert_eq!(report["runtime_versions"]["requested"]["node"], "22");
    assert!(
        report["runtime_versions"]["detected_node"]
            .as_str()
            .unwrap()
            .starts_with('v')
    );
    assert_eq!(
        entries(&parent.path().join("work")),
        ["cache", "report.json"]
    );
}

#[test]
fn custom_report_relative_and_absolute_paths_stay_inside_workdir() {
    let parent = tempfile::tempdir().unwrap();
    let output = run(
        parent.path(),
        &["--workdir", "work", "--report", "nested/custom.json"],
        EMPTY,
    );
    assert!(output.status.success(), "{output:?}");
    assert!(parent.path().join("work/nested/custom.json").is_file());
    let absolute = parent.path().join("work/absolute.json");
    let output = run(
        parent.path(),
        &["--workdir", "work", "--report", absolute.to_str().unwrap()],
        EMPTY,
    );
    assert!(output.status.success(), "{output:?}");
    assert!(absolute.is_file());
    assert_eq!(entries(parent.path()), ["work"]);
    assert_eq!(
        entries(&parent.path().join("work")),
        ["absolute.json", "cache", "nested"]
    );
}

#[test]
fn workdir_file_and_report_escape_are_usage_errors() {
    let parent = tempfile::tempdir().unwrap();
    fs::write(parent.path().join("file"), "unchanged").unwrap();
    assert_error(
        &run(parent.path(), &["--workdir", ""], EMPTY),
        2,
        "--workdir",
    );
    assert_error(
        &run(parent.path(), &["--workdir", "file"], EMPTY),
        2,
        "directory",
    );
    assert_error(
        &run(
            parent.path(),
            &["--workdir", "work", "--report", "../escaped.json"],
            EMPTY,
        ),
        2,
        "must not contain",
    );
    let outside = parent.path().join("escaped.json");
    assert_error(
        &run(
            parent.path(),
            &["--workdir", "work", "--report", outside.to_str().unwrap()],
            EMPTY,
        ),
        2,
        "inside --workdir",
    );
    assert_eq!(entries(parent.path()), ["file", "work"]);
    assert_eq!(
        fs::read_to_string(parent.path().join("file")).unwrap(),
        "unchanged"
    );
}

#[test]
fn repo_workdir_overlap_suggests_an_external_location() {
    let repo = tempfile::tempdir().unwrap();
    let output = run(
        repo.path(),
        &["--repo", ".", "--workdir", ".snail-work"],
        EMPTY,
    );
    assert_error(
        &output,
        2,
        "--workdir must not overlap repo (including symlinks)",
    );
    assert_error(&output, 2, "outside the repo, not /tmp");
    assert!(entries(repo.path()).is_empty());
}

#[test]
fn stdout_newline_policy_preserves_crlf_and_existing_blank_lines() {
    let parent = tempfile::tempdir().unwrap();
    let mut input: Value = serde_json::from_str(EMPTY).unwrap();
    for ending in ["", "\n", "\n\n", "\r\n"] {
        let code = format!("function sum(xs) {{ return xs; }}{ending}");
        input["original"]["code"] = json!(code);
        let output = run(parent.path(), &["--workdir", "work"], &input.to_string());
        assert!(output.status.success());
        let expected = if ending.is_empty() {
            format!("{code}\n")
        } else {
            code
        };
        assert_eq!(output.stdout, expected.as_bytes());
    }
}

#[test]
fn help_version_and_bad_flags_do_not_read_stdin_or_create_files() {
    let parent = tempfile::tempdir().unwrap();
    for arg in ["--help", "--version"] {
        let output = run(parent.path(), &[arg], "");
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(!output.stdout.is_empty());
    }
    assert_error(
        &run(parent.path(), &["--workdir", "work", "--mode", "turbo"], ""),
        2,
        "invalid value",
    );
    assert_error(
        &run(parent.path(), &["--wat"], ""),
        2,
        "unexpected argument",
    );
    assert!(entries(parent.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn cli_report_symlinks_cannot_escape_workdir() {
    use std::os::unix::fs::symlink;
    let parent = tempfile::tempdir().unwrap();
    fs::create_dir(parent.path().join("work")).unwrap();
    fs::create_dir(parent.path().join("outside")).unwrap();
    symlink(
        parent.path().join("outside"),
        parent.path().join("work/link"),
    )
    .unwrap();
    let output = run(
        parent.path(),
        &["--workdir", "work", "--report", "link/new/report.json"],
        EMPTY,
    );
    assert_error(&output, 2, "inside --workdir");
    assert!(entries(&parent.path().join("outside")).is_empty());
}

#[test]
fn manifest_failure_preserves_an_existing_report() {
    let parent = tempfile::tempdir().unwrap();
    fs::create_dir(parent.path().join("work")).unwrap();
    fs::write(parent.path().join("work/report.json"), "previous report").unwrap();
    assert_error(
        &run(parent.path(), &["--workdir", "work"], "not JSON"),
        3,
        "invalid JSON",
    );
    assert_eq!(
        fs::read_to_string(parent.path().join("work/report.json")).unwrap(),
        "previous report"
    );
    assert_eq!(entries(&parent.path().join("work")), ["report.json"]);
}

#[test]
fn filesystem_candidate_is_failed_and_cannot_write() {
    let parent = tempfile::tempdir().unwrap();
    let mut manifest: Value = serde_json::from_str(FULL).unwrap();
    manifest["candidates"][0]["code"] = json!(
        "require('fs').writeFileSync('executed.txt', 'should never run'); function sum(xs) { return 0; }"
    );
    let output = run(parent.path(), &["--workdir", "work"], &manifest.to_string());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(entries(parent.path()), ["work"]);
    assert_eq!(
        output.stdout,
        format!("{}\n", manifest["original"]["code"].as_str().unwrap()).as_bytes()
    );
}

#[test]
fn normal_typescript_is_not_mistaken_for_jsx() {
    let parent = tempfile::tempdir().unwrap();
    let mut input: Value = serde_json::from_str(FULL).unwrap();
    input["original"]["entry"] = json!("f");
    input["candidates"] = json!([]);
    for code in [
        "function f<T extends object>(x: T) { return x; }",
        "function f(x: Array<string | number>) { return x; }",
        "function f(x: Map<string, number>) { return x; }",
        "function f(a: number[]) { for (let i = 0; i<a.length; i++) a.map(x => x); }",
        "const f = <T,>(x: T) => x",
    ] {
        input["original"]["code"] = json!(code);
        let output = run(parent.path(), &["--workdir", "work"], &input.to_string());
        assert!(output.status.success(), "{code}: {output:?}");
        assert_eq!(output.stdout, format!("{code}\n").as_bytes());
    }
}

#[test]
fn thresholds_below_plan_floors_are_manifest_errors() {
    let parent = tempfile::tempdir().unwrap();
    let mut input: Value = serde_json::from_str(FULL).unwrap();
    for thresholds in [
        json!({"min_relative_gain":0}),
        json!({"min_relative_gain":0.099}),
        json!({"min_absolute_gain_us":0}),
        json!({"min_absolute_gain_us":0.99}),
    ] {
        input["thresholds"] = thresholds;
        assert_error(
            &run(parent.path(), &["--workdir", "work"], &input.to_string()),
            3,
            "min_absolute_gain_us >= 1 microsecond",
        );
    }
    input["thresholds"] = json!({"min_relative_gain":0.2, "min_absolute_gain_us":2});
    assert!(
        run(parent.path(), &["--workdir", "work"], &input.to_string())
            .status
            .success()
    );
}

#[test]
fn missing_workdir_message_collapses_clap_whitespace() {
    let parent = tempfile::tempdir().unwrap();
    let output = run(parent.path(), &[], "");
    assert_error(&output, 2, "--workdir");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr,
        "snail: the following required arguments were not provided: --workdir <WORKDIR>\n"
    );
    assert!(!stderr.contains("  "));
}

#[test]
fn stdin_over_eight_mib_is_a_manifest_error() {
    let parent = tempfile::tempdir().unwrap();
    let input = " ".repeat(8 * 1024 * 1024 + 1);
    assert_error(
        &run(parent.path(), &["--workdir", "work"], &input),
        3,
        "stdin exceeds 8 MiB",
    );
}
