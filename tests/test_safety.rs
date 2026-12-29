//! Correctness contracts for preflight guards; no timing winner is required.
use serde_json::{Value, json};
use std::process::{Command, Output};
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
static SERIAL: Mutex<()> = Mutex::new(());

fn execute(input: &Value, mode: &str) -> (Output, Value) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("manifest.json");
    let workdir = dir.path().join("work");
    std::fs::write(&file, input.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--mode",
            mode,
            "--no-cache",
            "--known-fixes",
            "off",
            "--manifest",
        ])
        .arg(file)
        .arg("--workdir")
        .arg(&workdir)
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    let report = std::fs::read(workdir.join("report.json"))
        .map(|value| serde_json::from_slice(&value).unwrap())
        .unwrap_or(Value::Null);
    (output, report)
}

fn input(language: &str, original: &str, candidates: &[&str]) -> Value {
    let mut value = json!({
        "version": 1, "language": language, "original": {"code": original, "entry": "f"},
        "candidates": candidates.iter().enumerate().map(|(i, code)|
            json!({"id": format!("v{i}"), "source":"agent", "code":code})).collect::<Vec<_>>(),
        "inputs":{"cases":[{"args":[1]}, {"args":[2]}], "types":[]}
    });
    if language == "python" {
        value["python"] = json!({"interpreter": std::env::var("SNAIL_TEST_PYTHON")
            .unwrap_or_else(|_| "python3.12".to_owned())});
    }
    value
}

#[cfg(target_os = "macos")]
fn assert_success(output: &Output, report: &Value) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(report.is_object(), "{report}");
}

fn assert_manifest_error(output: &Output, report: &Value, text: &str) {
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty() && report.is_null());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(text),
        "{:?}",
        output.stderr
    );
}

#[test]
fn pair_schema_refuses_bad_indexes_shapes_and_sql() {
    let mut value = input("js", "function f(x) { return x; }", &[]);
    for pairs in [
        json!(null),
        json!([[0, 0]]),
        json!([[0, 2]]),
        json!([[0]]),
        json!([[-1, 0]]),
        json!(vec![[0, 1]; 129]),
    ] {
        value["inputs"]["must_differ"] = pairs;
        let (out, report) = execute(&value, "quick");
        assert_manifest_error(&out, &report, "must_differ");
    }
    value["inputs"]["must_differ"] = json!([[0, 1]]);
    for language in ["sql", "sqlite"] {
        value["language"] = json!(language);
        let (out, report) = execute(&value, "quick");
        assert_manifest_error(&out, &report, "not supported for SQL or SQLite");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn must_differ_checks_real_values_and_rejects_candidate_collisions() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (language, original, collapsed, equal_original) in [
        (
            "ts",
            "async function f(x: number) { return [x]; }",
            "async function f(_: number) { return [1]; }",
            "function f(x: number, y: number) { return x ? [1] : [y]; }",
        ),
        (
            "python",
            "def f(x):\n    return [x]\n",
            "def f(x):\n    return [1]\n",
            "def f(x, y):\n    return [1] if x else [y]\n",
        ),
    ] {
        let mut value = input(language, original, &[original, collapsed]);
        value["inputs"]["must_differ"] = json!([[0, 1]]);
        let (out, report) = execute(&value, "quick");
        assert_success(&out, &report);
        assert!(
            matches!(
                report["candidates"][0]["status"].as_str(),
                Some("passed" | "winner")
            ),
            "{report}"
        );
        assert_eq!(report["candidates"][1]["status"], "failed", "{report}");
        assert!(
            report["candidates"][1]["reason"]
                .as_str()
                .unwrap()
                .contains("must_differ: UTC:explicit:0 and UTC:explicit:1 returned equal values"),
            "{report}"
        );
        assert_eq!(
            report["candidates"][1]["measurements"]["timed_calls_checked"],
            0
        );

        value["original"]["code"] = json!(equal_original);
        value["candidates"] = json!([]);
        value["inputs"]["cases"] = json!([{"args":[1,7]}, {"args":[0,1]}]);
        let (out, report) = execute(&value, "quick");
        assert_manifest_error(&out, &report, "returned equal values for the original");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn same_context_repeatability_names_first_changed_case_before_timing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "let n=0; function f(x) { return x === 2 ? ++n : x; }";
    let mut value = input("js", original, &["function f(x) { return x; }"]);
    value["inputs"].as_object_mut().unwrap().remove("types");
    let (out, report) = execute(&value, "quick");
    assert_success(&out, &report);
    assert_eq!(
        report["decision"]["reason"], "original_not_repeatable",
        "{report}"
    );
    let guidance = report["decision"]["guidance"].as_str().unwrap();
    assert!(
        guidance.contains("first differing case UTC:explicit:1"),
        "{guidance}"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains(guidance));
    assert!(report["pre_run_estimate"].is_null());
    assert_eq!(report["original_measurements"]["timed_calls_checked"], 0);
    assert_eq!(report["candidates"][0]["status"], "not evaluated");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), original);
}

#[test]
#[cfg(target_os = "macos")]
fn precise_estimate_and_sample_cap_are_reported_for_repeatable_original() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "function f(x) { return x + 1; }";
    let mut value = input("js", original, &[original]);
    value["inputs"].as_object_mut().unwrap().remove("types");
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    assert_eq!(report["max_samples_per_size"], 128);
    assert_eq!(report["pre_run_estimate"]["max_rounds"], 128);
    assert_eq!(report["pre_run_estimate"]["limit_ms"], 600_000);
    assert!(
        report["pre_run_estimate"]["estimated_ms"]
            .as_f64()
            .is_some_and(|v| v > 0.0 && v <= 600_000.0),
        "{report}"
    );
    for m in [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ] {
        assert_eq!(m["post_timing_checks_passed"], true, "{report}");
        assert!(
            (8..=128).contains(&m["samples_per_size"][0].as_u64().unwrap()),
            "{report}"
        );
    }
}

#[test]
#[cfg(target_os = "macos")]
fn precise_refuses_long_projection_before_any_measured_round() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "async function f(xs, pause) { if (xs.length === 100000) { for (let i = 0; i < 355; i++) await pause(); } return xs.length; }";
    let mut value = input("js", original, &[original]);
    value["inputs"] = json!({"cases":[],"types":[{"type":"array","items":{"type":"boolean"}}],"generated_sizes":[10,100,100000]});
    value["mocks"] = json!([{"name":"pause","asynchronous":true,"delay_ms":5}]);
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    assert_eq!(
        report["decision"]["reason"], "estimated_runtime_exceeded",
        "{report}"
    );
    assert!(
        report["pre_run_estimate"]["estimated_ms"].as_f64().unwrap() > 600_000.0,
        "{report}"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("use --mode quick"));
    assert_eq!(
        report["original_measurements"]["timings_per_size"],
        json!([])
    );
    assert!(
        report["original_measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            > 0
    );
}
