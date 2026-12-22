//! Outside macOS, SQLite execution fails closed before any template is read.
#![cfg(not(target_os = "macos"))]
use std::process::Command;

#[test]
fn sqlite_execution_fails_closed_without_the_macos_worker_boundary() {
    let root = tempfile::tempdir().unwrap();
    let template = root.path().join("template.db");
    std::fs::write(&template, b"not read on this platform").unwrap();
    let manifest = serde_json::json!({
        "version": 1, "language": "sqlite",
        "sqlite": {"template": template, "parameters": [{"type": "integer"}]},
        "original": {"code": "SELECT id FROM items WHERE code = ?"},
        "candidates": [{"id": "same", "code": "SELECT id FROM items WHERE code = ?", "source": "agent"}],
        "inputs": {"cases": [{"args": [1]}]}
    });
    let file = root.path().join("manifest.json");
    std::fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--mode", "quick", "--manifest"])
        .arg(&file)
        .arg("--workdir")
        .arg(root.path().join("run"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(6));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("SQLite execution requires macOS"), "{error}");
    let entries: Vec<_> = std::fs::read_dir(root.path().join("run"))
        .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default();
    assert!(
        entries
            .iter()
            .all(|name| !name.to_string_lossy().starts_with(".snail-sqlite-")),
        "{entries:?}"
    );
}
