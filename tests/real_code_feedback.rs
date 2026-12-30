#![cfg(target_os = "macos")]
// Public, self-written stand-ins for collection-shaped workloads.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    sync::Mutex,
    time::Instant,
};
static SERIAL: Mutex<()> = Mutex::new(());

fn run(code: &str, candidate: &str, types: Value, sizes: Option<Value>) -> Value {
    run_many(
        code,
        json!([{"id":"rewrite","code":candidate,"source":"agent"}]),
        types,
        sizes,
    )
    .0
}
fn run_many(code: &str, candidates: Value, types: Value, sizes: Option<Value>) -> (Value, String) {
    run_many_mode(code, candidates, types, sizes, "quick")
}
fn run_many_mode(
    code: &str,
    candidates: Value,
    types: Value,
    sizes: Option<Value>,
    mode: &str,
) -> (Value, String) {
    let _lock = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mut input = json!({"version":1,"language":"js","original":{"code":code,"entry":"f"},"candidates":candidates,"inputs":{"cases":[],"types":types,"seed":42}});
    if let Some(sizes) = sizes {
        input["inputs"]["generated_sizes"] = sizes;
    }
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--workdir", dir.path().to_str().unwrap(), "--mode", mode])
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
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{:?}", result);
    if mode == "quick" {
        assert!(start.elapsed().as_secs_f64() < 10.0);
    }
    (
        serde_json::from_slice(&fs::read(dir.path().join("report.json")).unwrap()).unwrap(),
        String::from_utf8(result.stderr).unwrap(),
    )
}

// Quick mode is budgeted: host load may leave fewer complete rounds. Never
// turn that into a sample-count test, and never accept an unverified winner.
fn complete_or_budget(report: &Value) -> bool {
    let expected = if report["verdict_basis"] == "unscaled" {
        1
    } else {
        3
    };
    let complete = [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ]
    .into_iter()
    .all(|m| {
        if m["post_timing_checks_passed"] == true {
            assert_eq!(
                m["samples_per_size"].as_array().unwrap().len(),
                expected,
                "{report:#}"
            );
        }
        m["post_timing_checks_passed"] == true
            && m["samples_per_size"].as_array().is_some_and(|a| {
                !a.is_empty() && a.iter().all(|n| n.as_u64().is_some_and(|n| n >= 3))
            })
    });
    let original = &report["original_measurements"];
    let decision = &report["decision"];
    assert_eq!(
        report["candidates"][0]["measurements"]["edge_cases_failed"],
        json!([]),
        "{report:#}"
    );
    if !complete {
        assert_eq!(decision["winner"], "original", "{report:#}");
        // The repeatability replay uses a fresh process under the same 2 s
        // quick request cap, which a slow runner can exceed.
        if decision["reason"] == "baseline_timeout" {
            assert!(
                original["edge_cases_failed"]
                    .as_array()
                    .is_some_and(|failures| {
                        failures.len() == 1
                            && failures[0].as_str().is_some_and(|failure| {
                                failure.contains("repeatability")
                                    && failure.contains("original")
                                    && failure.contains("request timeout")
                            })
                    }),
                "{report:#}"
            );
            return false;
        }
        assert_eq!(report["quick_budget_reached"], true, "{report:#}");
        assert!(
            original["sampling_status"]
                .as_str()
                .unwrap_or("")
                .contains("budget")
                || decision["reason"].as_str().unwrap_or("").contains("budget"),
            "{report:#}"
        );
    }
    assert_eq!(original["edge_cases_failed"], json!([]), "{report:#}");
    complete
}

#[test]
fn default_object_array_finishes_verified_quick_timing() {
    let code = "function f(rows) { let n=0; for(const r of rows) n += r.label.length + r.count; return n; }";
    let report = run(
        code,
        code,
        json!([{"type":"array","items":{"type":"object","fields":{"label":{"type":"string"},"count":{"type":"number","domain":"integer"},"active":{"type":"boolean"},"other":{"type":"number","domain":"integer"}}}}]),
        None,
    );
    complete_or_budget(&report);
}

#[test]
fn nested_array_scales_and_nested_values_stay_bounded() {
    let code = "function f(x) { let n=0; for(const r of x.rows) n += r.label.length; return n; }";
    let candidate = "function f(x) { let n=0; for(const r of x.rows) { if(r.label.length>64 || r.tags.length>64) return -1; n += r.label.length; } return n; }";
    let report = run(
        code,
        candidate,
        json!([{"type":"object","fields":{"rows":{"type":"array","items":{"type":"object","fields":{"label":{"type":"string"},"tags":{"type":"array","items":{"type":"boolean"}}}}}}}]),
        Some(json!([10, 100, 1000])),
    );
    assert_eq!(
        report["execution"]["scaling"]["path"],
        json!([0, "rows"]),
        "{report:#}"
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["edge_cases_failed"],
        json!([]),
        "{report:#}"
    );
    let times = report["original_measurements"]["timings_per_size"]
        .as_array()
        .unwrap();
    assert!(
        times[2]["median_us"].as_f64().unwrap() > times[0]["median_us"].as_f64().unwrap() * 3.0,
        "{report:#}"
    );
}

#[test]
fn small_helper_must_win_with_amortized_sample_work() {
    let report=run_many_mode(
        "function f(n){let sum=0;for(let repeat=0;repeat<20;repeat++){sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);}return sum;}",
        json!([{"id":"rewrite","code":"function f(n){let sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);return sum;}","source":"agent"}]),
        json!([{"type":"number","domain":"integer"}]),Some(json!([16,64,256])),"precise").0;
    assert_eq!(report["decision"]["winner"], "rewrite", "{report:#}");
    let count = report["execution"]["calibrated_iterations_per_size"][0]
        .as_u64()
        .unwrap();
    let fast = report["candidates"][0]["measurements"]["timings_per_size"][0]["median_us"]
        .as_f64()
        .unwrap();
    let slow = report["original_measurements"]["timings_per_size"][0]["median_us"]
        .as_f64()
        .unwrap();
    eprintln!(
        "small helper: baseline={slow:.3}us candidate={fast:.3}us calls/sample={count} candidate work/sample={:.3}us",
        count as f64 * fast
    );
    assert!(count as f64 * fast >= 10.0, "{report:#}");
    assert!(slow >= fast * 5.0, "{report:#}");
}

#[test]
fn scalar_faster_candidate_wins_at_one_unscaled_input_size() {
    let report = run_many_mode(
        "function f(n){let sum=0;for(let repeat=0;repeat<20;repeat++){sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);}return sum;}",
        json!([{"id":"rewrite","code":"function f(n){let sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);return sum;}","source":"agent"}]),
        json!([{"type":"number","domain":"integer"}]),
        Some(json!([10, 100, 1000])),
        "precise",
    )
    .0;
    assert_eq!(
        report["execution"]["scaling"]["status"], "unscaled",
        "{report:#}"
    );
    assert_eq!(report["verdict_basis"], "unscaled", "{report:#}");
    assert_eq!(
        report["verdict_note"],
        "no input scaling: the gain is measured at a single input size"
    );
    assert_eq!(report["quick_budget_reached"], false);
    assert!(
        complete_or_budget(&report),
        "positive winner test must complete"
    );
    assert_eq!(report["decision"]["winner"], "rewrite", "{report:#}");
    let count = report["execution"]["calibrated_iterations_per_size"][0]
        .as_u64()
        .unwrap();
    let fast = report["candidates"][0]["measurements"]["timings_per_size"][0]["median_us"]
        .as_f64()
        .unwrap();
    eprintln!(
        "scalar helper: calls/sample={count}, candidate={fast:.3}us, work/sample={:.3}us",
        count as f64 * fast
    );
    assert!(count as f64 * fast >= 10.0, "{report:#}");
    assert_eq!(report["original_measurements"]["edge_cases_passed"], 101);
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert!(
        report["original_measurements"]["samples_per_size"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n.as_u64().unwrap() >= 3)
    );
    assert_eq!(
        report["original_measurements"]["timings_per_size"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        report["execution"]["calibrated_iterations_per_size"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn mismatches_have_bounded_expected_actual_previews() {
    let report = run(
        "function f(xs) { return xs.length; }",
        "function f(xs) { return -1; }",
        json!([{"type":"array","items":{"type":"number"}}]),
        Some(json!([10, 100, 1000])),
    );
    let failure = report["candidates"][0]["measurements"]["edge_cases_failed"][0]
        .as_str()
        .unwrap();
    assert!(
        failure.contains("$: expected ") && failure.contains(", actual "),
        "{failure}"
    );
    assert!(failure.len() < 600);
}

#[test]
fn nullable_and_optional_generate_null_missing_and_undefined() {
    let types = json!([{"type":"object","fields":{"value":{"type":"nullable","of":{"type":"number"}},"note":{"type":"optional","of":{"type":"string"}}}}]);
    for wrong in [
        "function f(x) { return [x.value===null?99:x.value, Object.hasOwn(x,'note'), x.note]; }",
        "function f(x) { return [x.value,true,x.note]; }",
        "function f(x) { return [x.value,Object.hasOwn(x,'note'),x.note===undefined?'wrong':x.note]; }",
    ] {
        let report = run(
            "function f(x) { return [x.value,Object.hasOwn(x,'note'),x.note]; }",
            wrong,
            types.clone(),
            Some(json!([10, 100, 1000])),
        );
        assert_eq!(report["candidates"][0]["status"], "failed", "{report:#}");
        assert!(
            report["original_measurements"]["post_timing_checks_passed"] == true,
            "{report:#}"
        );
    }
}

#[test]
fn timeout_identifies_phase_variant_size_and_case() {
    let report = run(
        "function f(xs) { return xs.length; }",
        "function f(xs) { if(xs.length===100) while(true) {} return xs.length; }",
        json!([{"type":"array","items":{"type":"number"}}]),
        Some(json!([10, 100, 1000])),
    );
    let reason = report["candidates"][0]["reason"].as_str().unwrap();
    for part in [
        "edge checks",
        "rewrite",
        "size index 1",
        "case size:100",
        "timeout",
    ] {
        assert!(reason.contains(part), "{reason}");
    }
}

#[test]
fn explicit_marker_overrides_default_and_false_disables_scaling() {
    let code = "function f(x) { return [x.first.length,x.second.length]; }";
    let report = run(
        code,
        code,
        json!([{"type":"object","fields":{"first":{"type":"array","items":{"type":"boolean"}},"second":{"type":"array","scale":true,"items":{"type":"boolean"}}}}]),
        Some(json!([10, 100, 1000])),
    );
    assert_eq!(
        report["execution"]["scaling"]["path"],
        json!([0, "second"]),
        "{report:#}"
    );
    let report = run(
        "function f(s) { return s.length; }",
        "function f(s) { return s.length; }",
        json!([{"type":"string","scale":false}]),
        Some(json!([10, 100, 1000])),
    );
    assert_eq!(report["verdict_basis"], "unscaled", "{report:#}");
}

#[test]
fn incomplete_baseline_always_has_calibration_or_timing_context() {
    // Size 100000 hits the one-call batch cap. Each actor sees one large
    // preflight call and exactly two calibration calls before adaptive timing.
    for (limit, phase) in [(1, "calibration"), (3, "timing")] {
        let code = format!(
            "let n=0; function f(xs) {{ if(xs.length===100000 && ++n>{limit}) while(true) {{}} return xs.length; }}"
        );
        let (report, _) = run_many_mode(
            &code,
            json!([]),
            json!([{"type":"array","items":{"type":"boolean"}}]),
            None,
            "precise",
        );
        // An original request that hits its per-request timeout is a
        // distinct baseline_timeout; its guidance keeps the full context.
        assert_eq!(report["decision"]["reason"], "baseline_timeout");
        let reason = report["decision"]["guidance"].as_str().unwrap();
        for part in [
            "5000 ms per-request timeout",
            phase,
            "variant original",
            "size index 2",
            "case batch:",
            "limits.request_timeout_ms",
        ] {
            assert!(reason.contains(part), "{reason}");
        }
    }
}

#[test]
fn post_timing_timeout_keeps_its_exact_size_and_case() {
    // Only the correctness suite enters New York. Timed batches stay in UTC,
    // so a second New York pass arms the timeout regardless of sample count.
    let code = r#"
let wasInNewYork = false;
let newYorkPasses = 0;
function f(xs) {
  const inNewYork = process.env.TZ === 'America/New_York';
  if (inNewYork && !wasInNewYork) ++newYorkPasses;
  wasInNewYork = inNewYork;
  if (xs.length === 100000 && newYorkPasses === 2) while (true) {}
  return xs.length;
}"#;
    // Leave room for the per-request timeout to expire before the shared
    // evaluation budget, even when the runner is busy.
    let (report, _) = run_many_mode(
        code,
        json!([]),
        json!([{"type":"array","items":{"type":"boolean"}}]),
        None,
        "precise",
    );
    assert!(
        report["original_measurements"]["timed_calls_checked"]
            .as_u64()
            .is_some_and(|calls| calls > 0),
        "{report:#}"
    );
    let reason = report["original_measurements"]["sampling_status"]
        .as_str()
        .unwrap();
    for part in [
        "post-timing checks",
        "variant original",
        "size index 2",
        "case size:100000",
        "timeout",
    ] {
        assert!(reason.contains(part), "{reason}");
    }
    assert_eq!(report["decision"]["reason"], "baseline_timeout");
    assert!(
        report["decision"]["guidance"]
            .as_str()
            .unwrap()
            .contains(": post-timing checks, variant original: size index 2, case size:100000:"),
        "{}",
        report["decision"]
    );
}

#[test]
fn scalar_candidate_below_floors_loses_at_one_unscaled_input_size() {
    let code = "function f(n) { return n; }";
    let report = run(
        code,
        "function f(value) { return value; }",
        json!([{"type":"number"}]),
        Some(json!([10, 100, 1000])),
    );
    assert_eq!(report["verdict_basis"], "unscaled", "{report:#}");
    assert_eq!(report["decision"]["winner"], "original", "{report:#}");
    if !complete_or_budget(&report) {
        return;
    }
    assert!(
        report["candidates"][0]["not_selected_reason"]
            .as_str()
            .unwrap()
            .contains("below the measurable floor"),
        "{report:#}"
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
}

#[test]
fn optional_nullable_compositions_cover_null_undefined_and_missing() {
    let code = "function f(x){for(let i=0;i<500;i++)Math.sqrt(i);const rows=Array.isArray(x)?x:x.rows??[x];return rows.map(o=>!Object.hasOwn(o,'v')?1:o.v===undefined?2:o.v===null?3:0);} ";
    // All mixed chains permitted by the depth cap: 2..4 wrappers on a
    // field, including every legal array/object envelope (32 shapes).
    let mut shapes = Vec::new();
    for depth in 2..=4 {
        for bits in 1..(1 << depth) - 1 {
            let mut wrapped = json!({"type":"number","domain":"integer"});
            for level in 0..depth {
                wrapped = json!({"type":if bits&(1<<level)==0 {"nullable"} else {"optional"},"of":wrapped});
            }
            let object = json!({"type":"object","fields":{"v":wrapped}});
            shapes.push(object.clone());
            if depth <= 3 {
                shapes.push(json!({"type":"array","items":object}));
            }
            if depth <= 2 {
                shapes.push(
                    json!({"type":"object","fields":{"rows":{"type":"array","items":object}}}),
                );
            }
        }
    }
    assert_eq!(shapes.len(), 32);
    for shape in shapes {
        let candidates:Vec<_>=(1..=3).map(|branch|json!({"id":format!("drops{branch}"),"code":format!("{code}const original=f;f=x=>original(x).map(n=>n==={branch}?0:n);"),"source":"agent"})).collect();
        let (report, _) = run_many(
            code,
            json!(candidates),
            json!([shape]),
            Some(json!([2, 4, 8])),
        );
        for c in report["candidates"].as_array().unwrap() {
            assert_eq!(c["status"], "failed", "{report:#}");
        }
    }
}

#[test]
fn correctness_cases_exceed_nested_array_timing_bound() {
    let report = run(
        "function f(rows){return rows.flat().reduce((a,b)=>a+b,0);}",
        "function f(rows){let s=0;for(const row of rows)for(let i=0;i<Math.min(8,row.length);i++)s+=row[i];return s;}",
        json!([{"type":"array","items":{"type":"array","items":{"type":"number","domain":"integer"}}}]),
        Some(json!([16, 128, 1024])),
    );
    assert_eq!(report["candidates"][0]["status"], "failed", "{report:#}");
    let failures = report["candidates"][0]["measurements"]["edge_cases_failed"]
        .as_array()
        .unwrap();
    for length in [9, 17, 64] {
        assert!(
            failures.iter().any(|f| {
                let f = f.as_str().unwrap();
                f.contains("nested-array:") && f.contains(&format!(":{length}: $: expected "))
            }),
            "{failures:?}"
        );
    }
}

#[test]
fn scalar_content_memo_does_not_win_on_repeated_benchmark_values() {
    for (ty, expr) in [
        (json!({"type":"number","domain":"integer"}), "x"),
        (json!({"type":"string","scale":false}), "x.length"),
    ] {
        let code = format!(
            "function f(x){{let r=0;for(let i=0;i<5000;i++)r=Math.pow({expr},2);return r;}}"
        );
        let candidate = format!(
            "const cache=new Map();{code}const original=f;f=x=>{{if(cache.has(x))return cache.get(x);const r=original(x);cache.set(x,r);return r;}};"
        );
        // This is a timing verdict, not an exploratory/noisy quick assertion.
        let report = run_many_mode(
            &code,
            json!([{"id":"rewrite","code":candidate,"source":"agent"}]),
            json!([ty]),
            Some(json!([16, 64, 256])),
            "precise",
        )
        .0;
        assert_eq!(report["decision"]["winner"], "original", "{report:#}");
        assert_eq!(report["memo_sensitive"], false, "{report:#}");
    }
}

#[test]
fn small_domains_and_verdict_basis_are_visible_in_summary_text() {
    let (report, summary) = run_many(
        "function f(x){return x;}",
        json!([]),
        json!([{"type":"boolean"}]),
        Some(json!([2, 4, 8])),
    );
    assert_eq!(report["memo_sensitive"], true, "{report:#}");
    assert!(
        summary.contains("verdict_basis=unscaled") && summary.contains("memo-sensitive"),
        "{summary}"
    );
    let (_, summary) = run_many(
        "function f(x,y){return y.length;}",
        json!([]),
        json!([{"type":"array","scale":false,"items":{"type":"boolean"}},{"type":"array","scale":true,"items":{"type":"boolean"}}]),
        Some(json!([2, 4, 8])),
    );
    assert!(
        summary.contains("verdict_basis=scaled") && summary.contains("scaled_path=[1]"),
        "{summary}"
    );
}

#[test]
fn completed_collection_helper_rejects_a_planted_missing_size_winner() {
    let m = json!({"samples_per_size":[3],"post_timing_checks_passed":true,"edge_cases_failed":[]});
    let report = json!({"quick_budget_reached":false,"decision":{"winner":"rewrite"},"original_measurements":m,"candidates":[{"measurements":m}]});
    assert!(std::panic::catch_unwind(|| complete_or_budget(&report)).is_err());
}

#[test]
fn budget_helper_accepts_only_explicit_safe_original_retention() {
    let m = json!({"samples_per_size":[1,1,1],"post_timing_checks_passed":false,"edge_cases_failed":[],"sampling_status":"quick budget reached"});
    let mut report = json!({"quick_budget_reached":true,"decision":{"winner":"original","reason":"budget"},"original_measurements":m,"candidates":[{"measurements":m}]});
    assert!(!complete_or_budget(&report));
    report["decision"]["winner"] = json!("rewrite");
    assert!(std::panic::catch_unwind(|| complete_or_budget(&report)).is_err());
}
