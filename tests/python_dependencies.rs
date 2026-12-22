//! Offline distribution/module identity and ordinary dependency correctness.
#![cfg(target_os = "macos")]
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

static EXECUTION: Mutex<()> = Mutex::new(());
fn runtime() -> snail::python::Metadata {
    let selected = std::env::var_os("SNAIL_TEST_PYTHON").unwrap_or_else(|| "python3.12".into());
    snail::python::Metadata::discover(Path::new(&selected), &std::env::current_dir().unwrap())
        .unwrap()
}
fn run(
    root: &Path,
    interpreter: &Path,
    packages: &[&str],
    original: &str,
    candidate: &str,
) -> (Output, Value) {
    let manifest = json!({"version":1,"language":"python","python":{"interpreter":interpreter},
        "packages":packages,"original":{"code":original,"entry":"f"},
        "candidates":[{"id":"alternative","source":"agent","code":candidate}],
        "inputs":{"cases":[{"args":[[1,3,2]]}],"generated_sizes":[10,100,1000],
            "types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"seed":7}});
    let file = root.join("manifest.json");
    let work = root.join("run");
    let report = work.join("report.json");
    std::fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--mode", "quick", "--manifest"])
        .arg(file)
        .arg("--workdir")
        .arg(work)
        .arg("--report")
        .arg(&report)
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    let value = std::fs::read(&report)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    (output, value)
}
fn passed(output: &Output, report: &Value) {
    eprintln!(
        "Python import budget evidence: {}",
        json!({
            "budget_ms": report["execution"]["budget_ms"],
            "total_wall_ms": report["execution"]["total_wall_ms"],
            "startup_ms": report["execution"]["startup_ms"],
            "validation_ms": report["execution"]["validation_ms"],
        })
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        matches!(
            report["candidates"][0]["status"].as_str(),
            Some("passed" | "winner")
        ),
        "{report}"
    );
    assert_eq!(
        report["original_measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
}
fn environment(root: &Path, runtime: &snail::python::Metadata) -> PathBuf {
    use std::os::unix::fs::symlink;
    let environment = root.join("environment");
    let bin = environment.join("bin");
    let site = environment.join("lib/python3.12/site-packages");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(site.join("example_tools")).unwrap();
    std::fs::create_dir_all(site.join("example_tools-0.1.dist-info")).unwrap();
    let interpreter = bin.join("python");
    symlink(&runtime.resolved, &interpreter).unwrap();
    std::fs::write(
        environment.join("pyvenv.cfg"),
        format!(
            "home = {}\ninclude-system-site-packages = false\n",
            runtime.resolved.parent().unwrap().display()
        ),
    )
    .unwrap();
    std::fs::write(
        site.join("example_tools/__init__.py"),
        "from .values import total\n",
    )
    .unwrap();
    std::fs::write(
        site.join("example_tools/values.py"),
        "def total(xs):\n    return sum(xs)\n",
    )
    .unwrap();
    std::fs::write(
        site.join("example_tools-0.1.dist-info/METADATA"),
        "Metadata-Version: 2.1\nName: example-tools\nVersion: 0.1\n",
    )
    .unwrap();
    std::fs::write(
        site.join("example_tools-0.1.dist-info/top_level.txt"),
        "example_tools\n",
    )
    .unwrap();
    std::fs::write(site.join("example_tools-0.1.dist-info/RECORD"),"example_tools/__init__.py,,\nexample_tools/values.py,,\nexample_tools-0.1.dist-info/METADATA,,\nexample_tools-0.1.dist-info/top_level.txt,,\nexample_tools-0.1.dist-info/RECORD,,\n").unwrap();
    interpreter
}
#[test]
fn distribution_and_import_names_resolve_in_the_selected_environment() {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let interpreter = environment(root.path(), &runtime());
    let (output, report) = run(
        root.path(),
        &interpreter,
        &["example-tools"],
        "def f(xs):\n    import example_tools\n    return example_tools.total(xs)\n",
        "def f(xs):\n    from example_tools import total\n    return total(xs)\n",
    );
    passed(&output, &report);
    assert_eq!(
        report["python"]["distributions"][0]["name"],
        "example-tools"
    );
    assert_eq!(report["python"]["distributions"][0]["version"], "0.1");
}
#[test]
fn source_standard_library_imports_are_prepared_before_calls() {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime();
    let (output, report) = run(
        root.path(),
        &runtime.selected,
        &[],
        "def f(xs):\n    import json\n    return json.dumps(xs)\n",
        "def f(xs):\n    from json import dumps\n    return dumps(xs)\n",
    );
    passed(&output, &report);
}

#[test]
fn package_exception_owner_is_not_the_same_as_a_builtin_name() {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let interpreter = environment(root.path(), &runtime());
    std::fs::write(
        root.path()
            .join("environment/lib/python3.12/site-packages/example_tools/__init__.py"),
        "class ValueError(Exception):\n    pass\ndef fail(xs):\n    if not xs or xs[0] == 1:\n        raise ValueError('sample')\n    return len(xs)\n",
    )
    .unwrap();
    let (output, report) = run(
        root.path(),
        &interpreter,
        &["example-tools"],
        "def f(xs):\n    from example_tools import fail\n    return fail(xs)\n",
        "def f(xs):\n    if not xs or xs[0] == 1:\n        raise ValueError('sample')\n    return len(xs)\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        report["candidates"][0]["status"],
        "failed",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("mismatch")),
        "{}",
        report["decision"]
    );
}

#[test]
fn matching_package_exception_classes_remain_comparable() {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let interpreter = environment(root.path(), &runtime());
    std::fs::write(root.path().join("environment/lib/python3.12/site-packages/example_tools/__init__.py"),"class ExampleError(Exception):\n    pass\ndef evaluate(xs):\n    if not xs or xs[0] == 1:\n        raise ExampleError('sample')\n    return len(xs)\n").unwrap();
    let (output, report) = run(
        root.path(),
        &interpreter,
        &["example-tools"],
        "def f(xs):\n    from example_tools import evaluate\n    return evaluate(xs)\n",
        "def f(xs):\n    import example_tools\n    return example_tools.evaluate(xs)\n",
    );
    passed(&output, &report);
}
