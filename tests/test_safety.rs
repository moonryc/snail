//! Preflight correctness contracts and regressions against false timing wins.
use serde_json::{Value, json};
use std::process::{Command, Output};
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
static SERIAL: Mutex<()> = Mutex::new(());

#[cfg(target_os = "macos")]
#[path = "support/timing_trace.rs"]
mod timing_trace;

fn execute(input: &Value, mode: &str) -> (Output, Value) {
    execute_with(input, mode, &[])
}

fn execute_with(input: &Value, mode: &str, flags: &[&str]) -> (Output, Value) {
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
        .args(flags)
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
fn fresh_process_repeatability_detects_memoized_random_at_first_changed_case() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Reusing the first worker would read the same two memoized draws again.
    let original = "const memo = new Map(); function f(x) { if (x !== 2) return x; if (!memo.has(x)) memo.set(x, [Math.random(), Math.random()]); return memo.get(x); }";
    let value = input("js", original, &["function f(x) { return x; }"]);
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
fn fresh_process_repeatability_does_not_confuse_a_restarted_counter_with_variance() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "let n = 0; function f(x) { return x === 2 ? ++n : x; }";
    let (out, report) = execute(&input("js", original, &[]), "quick");
    assert_success(&out, &report);
    // A fresh process restarts the counter. Later checks can still detect drift.
    assert_ne!(
        report["decision"]["reason"], "original_not_repeatable",
        "{report}"
    );
    assert!(
        report["original_measurements"]["check_digest"].is_string(),
        "{report}"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn invalid_original_pair_takes_precedence_over_unrelated_process_variance() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "function f(x) { return x === 3 ? [Math.random(), Math.random()] : 0; }";
    let mut value = input("js", original, &[]);
    value["inputs"]["cases"] = json!([{"args":[1]}, {"args":[2]}, {"args":[3]}]);
    // Without the invalid pair, the unrelated third case is refused by replay.
    let (out, report) = execute(&value, "quick");
    assert_success(&out, &report);
    assert_eq!(
        report["decision"]["reason"], "original_not_repeatable",
        "{report}"
    );
    assert!(
        report["decision"]["guidance"]
            .as_str()
            .unwrap()
            .contains("first differing case UTC:explicit:2"),
        "{report}"
    );

    value["inputs"]["must_differ"] = json!([[0, 1]]);
    let (out, report) = execute(&value, "quick");
    assert_manifest_error(
        &out,
        &report,
        "must_differ: UTC:explicit:0 and UTC:explicit:1 returned equal values for the original",
    );
}

#[cfg(target_os = "macos")]
fn assert_complete_precise_measurements(measurements: &Value, size_count: usize, report: &Value) {
    assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
    assert!(
        measurements["timed_calls_checked"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "{report}"
    );
    let samples = measurements["samples_per_size"].as_array().unwrap();
    assert_eq!(samples.len(), size_count, "{report}");
    assert!(
        samples
            .iter()
            .all(|v| v.as_u64().is_some_and(|n| (8..=128).contains(&n))),
        "{report}"
    );
}

#[cfg(target_os = "macos")]
fn assert_precise_equivalence(report: &Value, size_count: usize, candidate_count: usize) {
    let original = &report["original_measurements"];
    assert!(original["check_digest"].is_string(), "{report}");
    let candidates = report["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), candidate_count, "{report}");
    for candidate in candidates {
        assert_eq!(candidate["status"], "passed", "{report}");
        assert_eq!(
            candidate["measurements"]["check_digest"], original["check_digest"],
            "{report}"
        );
    }
    for m in std::iter::once(original).chain(candidates.iter().map(|c| &c["measurements"])) {
        assert_complete_precise_measurements(m, size_count, report);
    }
    assert_eq!(report["decision"]["winner"], "original", "{report}");
}

#[test]
#[cfg(target_os = "macos")]
fn repeat_checks_do_not_make_a_heavier_equivalent_candidate_win() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for threshold in [3, 30] {
        // 3 puts the slowdown between the original and candidate check histories
        // in the old runner; 30 leaves both on the same side before sampling.
        let common = "let markers = 0; const pause = ms => new Promise(resolve => setTimeout(resolve, ms)); async function f(x) { if (x === 2) markers++;";
        let tail = format!(" if (x === 1 && markers >= {threshold}) await pause(10); return x; }}");
        let original = format!("{common}{tail}");
        let heavier = format!("{common} if (x === 1) await pause(2);{tail}");
        let (out, report) = execute(&input("js", &original, &[&heavier]), "precise");
        assert_success(&out, &report);
        assert_precise_equivalence(&report, 1, 1);
    }
}

#[test]
#[cfg(target_os = "macos")]
fn comment_only_copies_do_not_win_precise_sampling() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let body = "function f(xs){ let s=0; for(let k=0;k<3000000;k++) s+=k%3; return s===-1?[]:xs.map(x=>x*2);";
    let original = format!("{body} }}");
    let copies = [0, 1, 2, 3].map(|i| format!("{body} /*{i}*/ }}"));
    let mut value = input("js", &original, &copies.each_ref().map(String::as_str));
    value["inputs"] = json!({
        "cases": [{"args": [[1, 2, 3]]}],
        "types": [{"type": "array", "items": {"type": "number"}}]
    });
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    assert_precise_equivalence(&report, 3, 4);
    assert_same_source_disqualifications(&report);
}

#[test]
#[cfg(target_os = "macos")]
fn semantic_a_a_does_not_win_precise_sampling() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Renamed locals, reordered independent work, and a no-op all preserve
    // the function's result and work but bypass the same-source veto.
    let value = serde_json::from_str(include_str!("fixtures/aa_semantic.json")).unwrap();
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    assert_precise_equivalence(&report, 3, 3);
    for candidate in report["candidates"].as_array().unwrap() {
        assert_ne!(
            candidate["not_selected_reason"], "same executable source as original",
            "{report}"
        );
        assert_eq!(candidate["timings"], "measured", "{report}");
        assert_eq!(candidate["measurements"]["from_cache"], false, "{report}");
    }
    assert!(report.get("timing_trace").is_none(), "trace must be opt-in");
}

#[cfg(target_os = "macos")]
fn assert_same_source_disqualifications(report: &Value) {
    for candidate in report["candidates"].as_array().unwrap() {
        assert_eq!(
            candidate["not_selected_reason"], "same executable source as original",
            "{report}"
        );
    }
}

#[test]
#[cfg(target_os = "macos")]
fn failed_calibration_does_not_stop_the_surviving_variants_from_sampling() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "async function f(xs) { if (xs.length === 100000) await new Promise(resolve => setTimeout(resolve, 15)); return xs.length; }";
    let good = "async function f(xs) { return xs.length; }";
    // Pass edge checks and the first calibration, then fail at the largest size.
    // The estimator's arithmetic is covered with synthetic times, not this delay.
    let late_failure = "let largeCalls = 0; async function f(xs) { if (xs.length === 100000 && ++largeCalls === 3) { await new Promise(resolve => setTimeout(resolve, 10)); return -1; } return xs.length; }";
    let mut value = input("js", original, &[good, late_failure]);
    value["inputs"] = json!({
        "cases": [],
        "types": [{"type": "array", "items": {"type": "boolean"}}],
        "generated_sizes": [10, 100, 100000],
    });
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    let failed = &report["candidates"][1];
    assert_eq!(failed["status"], "failed", "{report}");
    let reason = failed["reason"].as_str().unwrap();
    assert!(
        reason.contains("calibration, variant v1, size index 2, case batch:1"),
        "{report}"
    );
    assert!(reason.contains("mismatch"), "{report}");
    assert_eq!(
        failed["measurements"]["timings_per_size"],
        json!([]),
        "{report}"
    );
    assert_ne!(
        report["decision"]["reason"], "estimated_runtime_exceeded",
        "{report}"
    );
    assert!(report["pre_run_estimate"].is_object(), "{report}");
    let survivor = &report["candidates"][0];
    assert!(
        matches!(survivor["status"].as_str(), Some("passed" | "winner")),
        "{report}"
    );
    assert_complete_precise_measurements(&report["original_measurements"], 3, &report);
    assert_complete_precise_measurements(&survivor["measurements"], 3, &report);
}

#[test]
#[cfg(target_os = "macos")]
fn diagnostic_replay_cannot_advance_the_sampling_oracle() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "let marked = false; function f(xs) { if (xs[0] === 'mark') marked = true; if (xs[0] === 'reset') marked = false; return marked ? -777 : xs.length; }";
    let equivalent = "let marked = false; function f(xs) { if (xs[0] === 'mark') marked = true; else if (xs[0] === 'reset') marked = false; return marked ? -777 : xs.length; }";
    // Only one large mismatch forces the original to rerun just `mark`.
    // An ordinary full check also calls `reset`; a diagnostic does not.
    let wrong = "let marked = false, first = true; function f(xs) { if (xs[0] === 'mark') { marked = true; if (first) { first = false; return Array(5000).fill(0); } } else if (xs[0] === 'reset') marked = false; return marked ? -777 : xs.length; }";
    let mut value = input("js", original, &[equivalent, wrong]);
    value["inputs"] = json!({
        "cases": [{"args": [["mark"]]}, {"args": [["reset"]]}],
        "types": [{"type": "array", "items": {"type": "boolean"}}],
        "generated_sizes": [4, 8, 12],
    });
    let (out, report) = execute_with(&value, "precise", &["--timing-trace"]);
    assert_success(&out, &report);
    let failed = &report["candidates"][1];
    assert_eq!(failed["status"], "failed", "{report}");
    assert!(
        failed["measurements"]["edge_cases_failed"][0]
            .as_str()
            .unwrap()
            .contains("UTC:explicit:0"),
        "{report}"
    );
    let survivor = &report["candidates"][0];
    assert!(
        matches!(survivor["status"].as_str(), Some("passed" | "winner")),
        "{report}"
    );
    assert_complete_precise_measurements(&report["original_measurements"], 3, &report);
    assert_complete_precise_measurements(&survivor["measurements"], 3, &report);
    let original = timing_trace::actor(&report, "primary", None, 0);
    let survivor = timing_trace::actor(&report, "primary", None, 1);
    let batches = timing_trace::assert_measured_pair(original, survivor, false);
    let oracle = timing_trace::actor(&report, "oracle", None, 0);
    assert_eq!(timing_trace::count(oracle, "oracle"), batches, "{oracle}");
    assert_eq!(timing_trace::count(oracle, "diagnose"), 0, "{oracle}");
    assert_eq!(timing_trace::count(oracle, "inspect"), 0, "{oracle}");
    let diagnostic = timing_trace::actor(&report, "diagnostic", None, 0);
    assert_eq!(
        timing_trace::count(diagnostic, "diagnose"),
        1,
        "{diagnostic}"
    );
    assert!(
        timing_trace::count(diagnostic, "inspect") > 0,
        "{diagnostic}"
    );
    assert_eq!(timing_trace::count(diagnostic, "sample"), 0, "{diagnostic}");
}

#[test]
#[cfg(target_os = "macos")]
fn precise_estimate_and_sample_cap_are_reported_for_an_exact_copy() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let original = "function f(x) { return x + 1; }";
    let mut value = input("js", original, &[original]);
    value["inputs"].as_object_mut().unwrap().remove("types");
    let (out, report) = execute(&value, "precise");
    assert_success(&out, &report);
    assert_eq!(report["max_samples_per_size"], 128);
    let estimate = &report["pre_run_estimate"];
    assert_eq!(estimate["min_rounds"], 8);
    assert_eq!(estimate["max_rounds"], 128);
    assert_eq!(estimate["limit_ms"], 600_000);
    let setup = estimate["setup_ms"].as_f64().unwrap();
    let round = estimate["round_ms"].as_f64().unwrap();
    assert!(setup > 0.0 && round > 0.0, "{report}");
    for (key, rounds) in [("min_estimated_ms", 8.0), ("estimated_ms", 128.0)] {
        assert!(
            (estimate[key].as_f64().unwrap() - (setup + round * rounds)).abs() < 1e-6,
            "{report}"
        );
    }
    assert_precise_equivalence(&report, 1, 1);
    assert_same_source_disqualifications(&report);
}
