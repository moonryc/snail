//! Python contracts exercise values, admission and state, not containment.
use serde_json::{Value, json};
use std::process::{Command, Output};
use std::sync::Mutex;

static EXECUTION: Mutex<()> = Mutex::new(());

#[path = "support/timing_trace.rs"]
mod timing_trace;

fn interpreter() -> String {
    std::env::var("SNAIL_TEST_PYTHON").unwrap_or_else(|_| "python3.12".into())
}
fn run(original: &str, candidate: &str) -> (Output, Value) {
    run_original(json!({"code":original,"entry":"f"}), candidate)
}
fn run_original(original: Value, candidate: &str) -> (Output, Value) {
    run_mode(original, candidate, "quick")
}
fn run_mode(original: Value, candidate: &str, mode: &str) -> (Output, Value) {
    run_inputs(
        original,
        candidate,
        mode,
        json!({
            "cases":[{"args":[[1,3,2]]}], "generated_sizes":[10,100,1000],
            "types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"seed":7
        }),
    )
}
fn run_inputs(original: Value, candidate: &str, mode: &str, inputs: Value) -> (Output, Value) {
    run_inputs_with(original, candidate, mode, inputs, &[])
}
fn run_inputs_with(
    original: Value,
    candidate: &str,
    mode: &str,
    inputs: Value,
    flags: &[&str],
) -> (Output, Value) {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let manifest = json!({
        "version":1,"language":"python","python":{"interpreter":interpreter()},
        "original":original,
        "candidates":[{"id":"alternative","code":candidate,"source":"agent"}],
        "inputs":inputs
    });
    let file = root.path().join("manifest.json");
    let report = root.path().join("run/report.json");
    std::fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let binary = if mode == "precise" {
        std::env::var_os("SNAIL_TEST_TIMING_BINARY").expect(
            "native timing contracts need a fresh release CLI; run python3 scripts/test.py --group python",
        )
    } else {
        env!("CARGO_BIN_EXE_snail").into()
    };
    let output = Command::new(binary)
        .args(["--mode", mode, "--manifest"])
        .arg(file)
        .arg("--workdir")
        .arg(root.path().join("run"))
        .arg("--report")
        .arg(&report)
        .args(flags)
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    let value = std::fs::read(&report)
        .ok()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or(Value::Null);
    (output, value)
}
#[test]
fn python_timed_requests_match_with_cache_enabled() {
    let code = "def f(x):\n    return x * 2\n";
    let (output, report) = run_inputs_with(
        json!({"code":code,"entry":"f"}),
        code,
        "quick",
        json!({"cases":[{"args":[7]}, {"args":[-3]}]}),
        &["--cache-timings", "--timing-trace"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["decision"]["winner"], "original", "{report}");
    assert_eq!(
        report["candidates"][0]["not_selected_reason"], "same executable source as original",
        "{report}"
    );
    for measurements in [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ] {
        assert_eq!(measurements["from_cache"], false, "{report}");
        assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
        assert_eq!(measurements["samples_per_size"], json!([3]), "{report}");
    }
    let original = timing_trace::actor(&report, "primary", None, 0);
    let alternative = timing_trace::actor(&report, "primary", None, 1);
    let batches = timing_trace::assert_measured_pair(original, alternative, true);
    let oracle = timing_trace::actor(&report, "oracle", None, 0);
    assert_eq!(timing_trace::count(oracle, "oracle"), batches, "{oracle}");
}

fn refused(output: &Output, report: &Value) {
    assert!(
        output.status.code() == Some(4)
            || matches!(
                report["candidates"][0]["status"].as_str(),
                Some("failed" | "unsupported" | "skipped")
            ),
        "status {:?}, report {report}, stderr {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    if report.is_null() {
        assert!(
            output.stdout.is_empty(),
            "unsupported input must not emit code"
        );
    } else {
        assert_eq!(report["decision"]["winner"], "original");
    }
}
fn complete_precise_samples(report: &Value, sizes: &[u64]) {
    for measurements in [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ] {
        assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
        for field in ["timings_per_size", "parent_wall_timings_per_size"] {
            let timings = measurements[field].as_array().unwrap();
            assert_eq!(
                timings
                    .iter()
                    .map(|timing| timing["size"].as_u64().unwrap())
                    .collect::<Vec<_>>(),
                sizes,
                "{report}"
            );
            assert!(
                timings
                    .iter()
                    .all(|timing| timing["samples"].as_u64().unwrap() >= 8),
                "{report}"
            );
        }
    }
}
fn precise_winner(original: &str, candidate: &str) {
    let (output, report) = run_mode(json!({"code":original,"entry":"f"}), candidate, "precise");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        report["decision"]["winner"],
        "alternative",
        "{report}; {}",
        String::from_utf8_lossy(&output.stderr)
    );
    complete_precise_samples(&report, &[10, 100, 1000]);
    let original_us = report["original_measurements"]["timings_per_size"][2]["median_us"]
        .as_f64()
        .unwrap();
    let candidate_us = report["candidates"][0]["measurements"]["timings_per_size"][2]["median_us"]
        .as_f64()
        .unwrap();
    assert!(
        original_us - candidate_us >= 50.0,
        "positive contract needs a meaningful body gain: {report}"
    );
}
// Positive counterparts to the independent-clock negative selection contract.
#[test]
fn clear_python_body_wins_are_selected_at_normal_sizes() {
    precise_winner(
        "def f(xs):\n    length = 0\n    for repeat in range(32):\n        length = 0\n        for value in xs:\n            length += 1\n    return length\n",
        "def f(xs):\n    return len(xs)\n",
    );
}
#[test]
fn clear_python_control_is_selected_at_default_sizes() {
    let (output, report) = run_inputs(
        json!({"code":"def f(xs):\n    total = 0\n    for index in range(200000):\n        total += index % 3\n    result = []\n    for repeat in range(16):\n        result = [value * 2 for value in xs]\n    return result\n", "entry":"f"}),
        "def f(xs):\n    return [value * 2 for value in xs]\n",
        "precise",
        json!({"cases":[{"args":[[1,3,2]]}],"types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"seed":7}),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        report["decision"]["winner"],
        "alternative",
        "{report}; {}",
        String::from_utf8_lossy(&output.stderr)
    );
    complete_precise_samples(&report, &[10, 1000, 100000]);
    let baseline = report["original_measurements"]["timings_per_size"][2]["median_us"]
        .as_f64()
        .unwrap();
    let candidate = report["candidates"][0]["measurements"]["timings_per_size"][2]["median_us"]
        .as_f64()
        .unwrap();
    assert!(
        baseline >= candidate * 2.0,
        "gating positive must be a clear body win: {report}"
    );
}
#[test]
fn small_python_body_wins_are_selected_at_normal_sizes() {
    precise_winner(
        "def f(xs):\n    copied = xs\n    for repeat in range(16):\n        copied = [value for value in copied]\n    return copied\n",
        "def f(xs):\n    return xs[:]\n",
    );
}
#[test]
fn cyclic_garbage_cost_cannot_be_shifted_out_of_python_measurements() {
    // Calibrate only the fixture's inert loop, using the same native path and
    // batch policy as the assertion run. Never choose a layout from its verdict.
    let mut iterations = 32768_u64;
    let mut attempts = 0;
    let (output, report) = loop {
        attempts += 1;
        let original = format!(
            "def f(value):\n    total = 0\n    for index in range({iterations}):\n        total += index\n    return value\n"
        );
        let (output, report) = run_inputs(
            json!({"code":original, "entry":"f"}),
            "def f(value):\n    cycle = [None] * 1024000\n    cycle.append(cycle)\n    return value\n",
            "precise",
            json!({"cases":[{"args":[7]}],"types":[{"type":"number","domain":"integer"}],"seed":11}),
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
        complete_precise_samples(&report, &[10]);
        let original = report["original_measurements"]["timings_per_size"][0]["median_us"]
            .as_f64()
            .unwrap();
        let measured = &report["candidates"][0]["measurements"];
        let candidate = measured["timings_per_size"][0]["median_us"]
            .as_f64()
            .unwrap();
        let finalization = measured["native_gain_floor"]["excess_by_phase_us"]["finalization"]
            .as_f64()
            .unwrap();
        let gain = original - candidate;
        let layout = candidate <= original * 0.8 && gain <= finalization * 0.5;
        eprintln!(
            "cyclic garbage calibration {attempts}: iterations={iterations} original_us={original:.3} candidate_us={candidate:.3} finalization_excess_us={finalization:.3} layout={layout}"
        );
        if layout || attempts == 4 {
            assert!(
                layout,
                "unable to establish cyclic-garbage fixture body/cleanup separation: {report}"
            );
            break (output, report);
        }
        assert!(
            original > 0.0 && candidate > 0.0 && finalization > 0.0,
            "{report}"
        );
        let target = candidate + (candidate * 0.5).min(finalization * 0.25);
        let desired = (iterations as f64 * target / original).ceil();
        assert!((1024.0..=8_388_608.0).contains(&desired), "{report}");
        // Damping accommodates the allocator's response to a changed batch size.
        iterations = (iterations + desired as u64).div_ceil(2);
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["candidates"][0]["status"], "passed", "{report}");
    assert_eq!(report["decision"]["winner"], "original", "{report}");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("parent-measured"),
        "{report}"
    );
    let original = report["original_measurements"]["timings_per_size"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["median_us"]
        .as_f64()
        .unwrap();
    let candidate = report["candidates"][0]["measurements"]["timings_per_size"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["median_us"]
        .as_f64()
        .unwrap();
    assert!(
        candidate < original * 0.9 && original - candidate >= 1.0,
        "{report}"
    );
    complete_precise_samples(&report, &[10]);
    let measurements = &report["candidates"][0]["measurements"];
    let diagnostic = &measurements["native_gain_floor"];
    let charged = diagnostic["excess_trusted_phase_us"].as_f64().unwrap();
    let finalization = diagnostic["excess_by_phase_us"]["finalization"]
        .as_f64()
        .unwrap();
    assert!(
        finalization > 0.0 && (charged - finalization).abs() <= finalization * 0.25,
        "{report}"
    );
    let parent = measurements["parent_wall_timings_per_size"][0]["median_us"]
        .as_f64()
        .unwrap();
    assert!(
        parent - candidate >= charged * 0.75 && parent - candidate <= charged * 1.25,
        "{report}"
    );
    eprintln!(
        "cyclic garbage accounting: original_us={original:.3} candidate_us={candidate:.3} finalization_excess_us={finalization:.3} parent_us={parent:.3}"
    );
}
#[test]
fn post_call_arguments_are_part_of_python_outcomes() {
    let (output, report) = run(
        "def f(xs):\n    return xs[::-1]\n",
        "def f(xs):\n    result = xs[::-1]\n    xs.reverse()\n    return result\n",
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
            .unwrap()
            .contains("argument")
    );
}
#[test]
fn pinned_native_standard_library_imports_complete_the_protocol() {
    let (output, report) = run(
        "def f(xs):\n    from math import floor\n    return floor(sum(xs))\n",
        "def f(xs):\n    import math\n    return math.floor(sum(xs))\n",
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
#[test]
fn python_return_input_alias_is_not_a_copy() {
    let (output, report) = run(
        "def f(xs):\n    return xs[:]\n",
        "def f(xs):\n    return xs\n",
    );
    refused(&output, &report);
}
#[test]
fn python_equivalent_mutation_control_passes() {
    let (output, report) = run(
        "def f(xs):\n    xs.reverse()\n    return xs\n",
        "def f(xs):\n    xs.reverse()\n    result = xs\n    return result\n",
    );
    assert!(
        matches!(
            report["candidates"][0]["status"].as_str(),
            Some("passed" | "winner")
        ),
        "{}: {report}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(report["python"]["interpreter_settings"]["gc_enabled"], true);
    assert_eq!(
        report["python"]["interpreter_settings"]["gc_thresholds"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        report["python"]["interpreter_settings"]["recursion_limit"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        report["python"]["interpreter_settings"]["thread_switch_interval_seconds"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert!(
        report["python"]["interpreter_settings"]["live_os_threads"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(report["execution"]["heap_limit_mib"].is_null());
}
#[test]
fn python_deferred_finalizers_are_refused_before_execution() {
    let original = "def f(xs):\n    return xs[:]\n";
    for candidate in [
        "def f(xs):\n    class Cleanup:\n        def __del__(self):\n            xs.reverse()\n    cleanup = Cleanup()\n    cleanup.cycle = cleanup\n    return xs[:]\n",
        "def f(xs):\n    import weakref\n    class Item:\n        pass\n    item = Item()\n    item.cycle = item\n    weakref.finalize(item, xs.reverse)\n    return xs[:]\n",
        "def f(xs):\n    import weakref\n    class Item:\n        pass\n    item = Item()\n    item.cycle = item\n    reference = weakref.ref(item, lambda _: xs.reverse())\n    return xs[:]\n",
    ] {
        let (output, report) = run(original, candidate);
        refused(&output, &report);
    }
}
#[test]
fn python_later_call_trace_and_profile_hooks_are_refused() {
    for hook in ["settrace", "setprofile"] {
        let candidate = format!(
            "def f(xs):\n    import sys\n    def later(frame, event, arg):\n        xs.reverse()\n        return later\n    sys.{hook}(later)\n    return xs[:]\n"
        );
        let (output, report) = run("def f(xs):\n    return xs[:]\n", &candidate);
        refused(&output, &report);
    }
}
#[test]
fn python_registration_and_gc_admission_bans_are_named() {
    for (module, expression, name) in [
        ("gc", "gc.disable()", "gc"),
        ("atexit", "atexit.register(lambda: None)", "atexit"),
        (
            "signal",
            "signal.signal(signal.SIGINT, lambda *_: None)",
            "signal",
        ),
        ("sys", "sys.addaudithook(lambda *_: None)", "addaudithook"),
    ] {
        let candidate =
            format!("def f(xs):\n    import {module}\n    {expression}\n    return xs[:]\n");
        let (output, report) = run("def f(xs):\n    return xs[:]\n", &candidate);
        refused(&output, &report);
        assert!(format!("{report} {}", String::from_utf8_lossy(&output.stderr)).contains(name));
    }
}

#[test]
fn unused_method_receiver_is_adapted_without_executing_file_context() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rows.py");
    std::fs::write(&path,"raise RuntimeError('not executed')\nclass Rows:\n    @classmethod\n    def f(cls,xs):\n        return sorted(xs)\n").unwrap();
    let (output, report) = run_original(
        json!({"entry":"f","code_file":{"path":path,"start_line":3,"end_line":5}}),
        "def f(xs):\n    return sorted(xs)\n",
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
        "{}",
        report["candidates"][0]["reason"]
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

#[test]
fn slow_python_original_reports_baseline_timeout_with_the_configured_limit() {
    let _serial = EXECUTION.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    // Force the first largest-size check to reach the per-request cap,
    // independent of how quickly the host can execute a fixed loop.
    let original = "def f(xs):\n    if len(xs) == 1000:\n        while True:\n            pass\n    return len(xs)\n";
    let manifest = json!({
        "version":1,"language":"python","python":{"interpreter":interpreter()},
        "original":{"code":original,"entry":"f"},
        "candidates":[{"id":"alternative","code":"def f(xs):\n    return len(xs)\n","source":"agent"}],
        "inputs":{"cases":[{"args":[[1,3,2]]}],"generated_sizes":[10,100,1000],
            "types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"seed":7},
        "limits":{"request_timeout_ms":1000}
    });
    let file = root.path().join("manifest.json");
    let report = root.path().join("run/report.json");
    std::fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--mode", "quick", "--manifest"])
        .arg(file)
        .arg("--workdir")
        .arg(root.path().join("run"))
        .arg("--report")
        .arg(&report)
        .env("SNAIL_USAGE_LOG", "off")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(
        report["decision"]["reason"], "baseline_timeout",
        "{report:#}"
    );
    assert_eq!(report["execution"]["request_timeout_ms"], 1000);
    let guidance = report["decision"]["guidance"].as_str().unwrap();
    assert!(
        guidance.contains("longer than the 1000 ms per-request timeout"),
        "{guidance}"
    );
    assert!(guidance.contains("variant original"), "{guidance}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("snail: baseline_timeout: "),
        "{output:?}"
    );
}
