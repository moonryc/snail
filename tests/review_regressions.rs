//! Small, self-contained correctness proofs. No containment probes.
use serde_json::{Value, json};

fn plan(original: Value, candidate: &str) -> Value {
    json!({"version":1,"language":"js","original":original,"candidates":[{"id":"wrong","source":"agent","code":candidate}],"inputs":{"types":[{"type":"number","domain":"integer"}],"cases":[{"args":[-1]},{"args":[1]}],"generated_sizes":[16,64,256]}})
}
#[path = "review_regressions/context.rs"]
mod context;
#[path = "review_regressions/keyset.rs"]
mod keyset;
#[cfg(target_os = "macos")]
#[path = "review_regressions/outcomes.rs"]
mod outcomes;

#[cfg(target_os = "macos")]
fn run(root: &std::path::Path, input: &Value) -> Value {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--workdir",
            root.join("run").to_str().unwrap(),
            "--known-fixes",
            "off",
            "--mode",
            "quick",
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
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_slice(&std::fs::read(root.join("run/report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "original");
    report
}

#[cfg(target_os = "macos")]
#[path = "review_regressions/mutation.rs"]
mod mutation;
