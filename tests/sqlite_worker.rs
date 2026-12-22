//! Internal worker launch/input contracts; no database or policy is installed.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn sqlite_worker_rejects_an_invalid_bootstrap_record() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .arg("--_sqlite-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"null\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("SQLite worker"), "{error}");
}
