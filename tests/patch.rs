use std::fs;
use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn run(root: &std::path::Path, manifest: Value, extra: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root)
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--workdir",
            "run",
            "--emit",
            "patch",
            "--known-fixes",
            "off",
        ])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(manifest.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
fn manifest(original: Value) -> Value {
    json!({"version":1,"language":"ts","original":original,"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}]}})
}

#[test]
fn patch_requires_an_original_range_before_running_code() {
    let root = tempfile::tempdir().unwrap();
    let out = run(
        root.path(),
        manifest(json!({"code":"function f(x) { return x; }","entry":"f"})),
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires original.code_file"));
    assert!(out.stdout.is_empty());
}

#[test]
fn report_cannot_overwrite_the_patch() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("value.ts"),
        "function f(x) { return x; }\n",
    )
    .unwrap();
    let out = run(
        root.path(),
        manifest(json!({"code_file":{"path":"value.ts","start_line":1,"end_line":1},"entry":"f"})),
        &["--report", "./winner.patch"],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("report must differ from winner.patch"));
    assert!(!root.path().join("run/winner.patch").exists());
}

#[test]
fn patch_output_cannot_replace_its_input_file() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("run")).unwrap();
    let source = "function f(x) { return x; }\n";
    fs::write(root.path().join("run/winner.patch"), source).unwrap();
    let out = run(
        root.path(),
        manifest(
            json!({"code_file":{"path":"run/winner.patch","start_line":1,"end_line":1},"entry":"f"}),
        ),
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(root.path().join("run/winner.patch")).unwrap(),
        source
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_measured_winner_emits_an_applicable_range_only_patch() {
    let root = tempfile::tempdir().unwrap();
    let before = "// untouched prefix\nexport function f(xs: string[]) {\n const out: string[] = [];\n for(const x of xs) if(!out.includes(x)) out.push(x);\n return out;\n}\n// untouched suffix\n";
    fs::write(root.path().join("value.ts"), before).unwrap();
    let mut input =
        manifest(json!({"code_file":{"path":"value.ts","start_line":2,"end_line":6},"entry":"f"}));
    input["candidates"] = json!([{"id":"rewrite","source":"agent","code":"function f(xs: string[]) { return [...new Set(xs)]; }"}]);
    input["inputs"] = json!({"cases":[{"args":[["a","a","b"]]}],"types":[{"type":"array","items":{"type":"string"}}],"generated_sizes":[128,256,512]});
    let out = run(root.path(), input, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(root.path().join("run/report.json")).unwrap()).unwrap();
    assert_eq!(
        report["decision"]["winner"], "rewrite",
        "{}",
        report["decision"]
    );
    assert_eq!(
        fs::read_to_string(root.path().join("value.ts")).unwrap(),
        before
    );
    let patch = fs::read_to_string(root.path().join("run/winner.patch")).unwrap();
    assert!(patch.contains("# range: 2-6\n# original-range-sha256:"));
    let applied = Command::new("git")
        .current_dir(root.path())
        .args(["apply", "--unidiff-zero", "run/winner.patch"])
        .output()
        .unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let after = fs::read_to_string(root.path().join("value.ts")).unwrap();
    assert!(after.starts_with("// untouched prefix\nexport function f("));
    assert!(after.ends_with("// untouched suffix\n"));
    assert!(after.contains("new Set(xs)"));
}

#[cfg(target_os = "macos")]
#[test]
fn changed_import_after_measurement_refuses_emission_but_keeps_report() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("value.ts"),
        "import {double} from './util';\nexport function f(x:number) { return double(x); }\n",
    )
    .unwrap();
    let helper = root.path().join("util.ts");
    fs::write(
        &helper,
        "export function double(x:number) { return x*2; }\n",
    )
    .unwrap();
    let input =
        manifest(json!({"code_file":{"path":"value.ts","start_line":2,"end_line":2},"entry":"f"}));
    let mut parsed =
        snail::manifest::parse_with_base(input.to_string().as_bytes(), root.path()).unwrap();
    let workspace = snail::report::Workspace::create(&root.path().join("run")).unwrap();
    let report = snail::execution::evaluate(&mut parsed, snail::Mode::Quick, &workspace).unwrap();
    assert!(report.original_measurements.post_timing_checks_passed);
    let document = serde_json::to_vec(&report).unwrap();
    let winner = report.decision.winner.clone();
    drop(report);
    let code = &parsed.manifest.original.code;
    assert!(snail::patch::render(&parsed, &winner, code).is_ok());
    fs::write(
        &helper,
        "export function double(x:number) { return x*3; }\n",
    )
    .unwrap();
    fs::write(workspace.root().join("winner.patch"), "").unwrap();
    let error =
        snail::patch::emit(&parsed, &winner, code, &workspace, None, &document).unwrap_err();
    assert_eq!(error.code as u8, 3);
    assert!(!workspace.root().join("winner.patch").exists());
    let report: Value =
        serde_json::from_slice(&fs::read(workspace.root().join("report.json")).unwrap()).unwrap();
    assert!(
        report["patch_refusal"]
            .as_str()
            .unwrap()
            .contains("file changed since the run")
    );
    assert_eq!(report["decision"]["winner"], "original");
}
