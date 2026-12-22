//! Local Python tooling contracts; no candidate or dependency initialization.
#![cfg(target_os = "macos")]
use serde_json::Value;
use std::process::Command;
use std::sync::Mutex;
static TOOLS: Mutex<()> = Mutex::new(());
fn interpreter() -> String {
    std::env::var("SNAIL_TEST_PYTHON").unwrap_or_else(|_| "python3.12".into())
}
#[test]
fn init_python_emits_explicit_schema_and_selected_interpreter() {
    let _serial = TOOLS.lock().unwrap_or_else(|error| error.into_inner());
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["init", "--lang", "python", "--interpreter", &interpreter()])
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["language"], "python");
    assert_eq!(value["original"]["entry"], "f");
    assert_eq!(value["inputs"]["types"][0]["domain"], "integer");
    assert!(value["python"]["interpreter"].as_str().is_some());
    snail::manifest::parse_with_base(&output.stdout, std::path::Path::new(".")).unwrap();
}
#[test]
fn init_python_proves_annotated_method_range_without_running_context() {
    let _serial = TOOLS.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("rows.py");
    std::fs::write(&source,"raise RuntimeError('not executed')\nclass Rows:\n    @staticmethod\n    def f(xs: 'list[int]'):\n        return sorted(xs)\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "init",
            "--lang",
            "python",
            "--interpreter",
            &interpreter(),
            "--code-file",
        ])
        .arg(&source)
        .args(["--lines", "3-5"])
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["original"]["entry"], "f");
    assert_eq!(value["original"]["code_file"]["start_line"], 3);
    assert_eq!(value["inputs"]["types"][0]["type"], "array");
    assert_eq!(value["inputs"]["types"][0]["items"]["domain"], "integer");
    std::fs::write(&source, "def f(xs):\n    return sorted(xs)\n").unwrap();
    let refused = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "init",
            "--lang",
            "python",
            "--interpreter",
            &interpreter(),
            "--code-file",
        ])
        .arg(&source)
        .args(["--lines", "1-2"])
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("annotation"));
}
#[test]
fn doctor_python_checks_its_worker_without_requiring_node() {
    let _serial = TOOLS.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "doctor",
            "--json",
            "--interpreter",
            &interpreter(),
            "--workdir",
        ])
        .arg(root.path())
        .env("PATH", "")
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = value.as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|check| check["check"] == "python_worker" && check["status"] == "ok"),
        "{value}"
    );
    assert!(!checks.iter().any(|check| check["check"] == "node"));
}
#[test]
fn doctor_python_reports_missing_selected_runtime_as_failed_check() {
    let _serial = TOOLS.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["doctor", "--json", "--interpreter"])
        .arg(root.path().join("missing-python"))
        .args(["--workdir"])
        .arg(root.path())
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        value
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["check"] == "python_worker" && check["status"] == "failed")
    );
}
