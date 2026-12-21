#[cfg(target_os = "macos")]
use serde_json::{Value, json};
use std::fs;
#[cfg(target_os = "macos")]
use std::io::Write;
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "macos")]
use std::process::{Output, Stdio};

fn repo(root: &Path, helper: &str) -> std::path::PathBuf {
    let repo = root.join("project");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("package.json"),
        r#"{"name":"relative-fixture","private":true}"#,
    )
    .unwrap();
    fs::write(repo.join("src/task.ts"), "import { double } from './util';\nexport function f(xs: number[]) { return xs.map(x => double(x)); }\n").unwrap();
    fs::write(repo.join("src/util.ts"), helper).unwrap();
    repo
}
#[cfg(target_os = "macos")]
fn run(root: &Path, input: &Value) -> (Output, Option<Value>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root)
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--workdir",
            root.join("run").to_str().unwrap(),
            "--known-fixes",
            "off",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let report = fs::read(root.join("run/report.json"))
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap());
    (output, report)
}
#[cfg(target_os = "macos")]
fn manifest() -> Value {
    json!({"version":1,"language":"ts","original":{"code_file":{"path":"project/src/task.ts","start_line":2,"end_line":2},"entry":"f"},"candidates":[{"id":"replacement","source":"agent","code":"function f(xs: number[]) { const out: number[] = []; for (const x of xs) out.push(double(x)); return out; }"}],"inputs":{"types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"cases":[{"args":[[1,2,3]]}],"generated_sizes":[16,64,256]}})
}

#[cfg(target_os = "macos")]
#[test]
fn recursive_pure_imports_use_the_original_file_directory_and_context() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(
        root.path(),
        "import { factor } from './constants';\nexport function double(x: number): number { return x*factor; }\n",
    );
    fs::write(repo.join("src/constants.ts"), "export const factor = 2;\n").unwrap();
    let (output, report) = run(root.path(), &manifest());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = report.unwrap();
    assert_eq!(
        report["original_measurements"]["post_timing_checks_passed"],
        true
    );
    assert!(
        matches!(
            report["candidates"][0]["status"].as_str(),
            Some("passed" | "winner")
        ),
        "{}",
        report["candidates"][0]["reason"]
    );
    assert!(report["packages"]["module_graph_hash"].is_string());
}

#[cfg(target_os = "macos")]
#[test]
fn cycles_calls_global_assignments_and_mutable_exports_are_refused() {
    for (helper, extra, reason) in [
        (
            "import { factor } from './constants'; export function double(x: number) { return x*factor; }",
            "import { double } from './util'; export const factor = double;",
            "cycle",
        ),
        (
            "Math.max(1,2); export function double(x: number) { return x*2; }",
            "",
            "top-level",
        ),
        (
            "globalThis.flag = 1; export function double(x: number) { return x*2; }",
            "",
            "top-level",
        ),
        (
            "export let factor = 2; export function double(x: number) { factor = 3; return x*factor; }",
            "",
            "mutable export",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let repo = repo(root.path(), helper);
        fs::write(repo.join("src/constants.ts"), extra).unwrap();
        let (output, _) = run(root.path(), &manifest());
        assert_eq!(
            output.status.code(),
            Some(4),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn doctor_and_init_name_a_missing_package_and_resolution_directory() {
    let root = tempfile::tempdir().unwrap();
    let repo = repo(root.path(), "");
    fs::write(
        repo.join("package.json"),
        r#"{"name":"relative-fixture","private":true,"dependencies":{"missing-helper":"1.0.0"}}"#,
    )
    .unwrap();
    fs::write(repo.join("src/task.ts"),"import { double } from 'missing-helper';\nexport function f(x: number) { return double(x); }\n").unwrap();
    let expected = format!(
        "package missing-helper not found (looked in: {})",
        repo.display()
    );
    let doctor = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(&repo)
        .env("SNAIL_USAGE_LOG", "off")
        .args(["--repo", repo.to_str().unwrap(), "doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&doctor.stdout).contains(&expected),
        "{}",
        String::from_utf8_lossy(&doctor.stdout)
    );
    let init = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(&repo)
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--repo",
            repo.to_str().unwrap(),
            "init",
            "--lang",
            "ts",
            "--code-file",
            "src/task.ts",
            "--lines",
            "2-2",
        ])
        .output()
        .unwrap();
    assert_eq!(init.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&init.stderr).contains(&expected),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(init.stdout.is_empty());
}
