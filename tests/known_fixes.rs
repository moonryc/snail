// Self-written public examples only. Serial timing, dedicated disposable DB.
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
    time::Instant,
};
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn example(rule: &str, skip: bool) -> Value {
    let path = format!(
        "{}/examples/known-fixes/{rule}/{}.json",
        env!("CARGO_MANIFEST_DIR"),
        if skip { "skip" } else { "manifest" }
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn run(m: &Value, url: Option<&str>, extra: &[&str]) -> Value {
    run_mode(m, url, extra, "quick")
}
fn run_mode(m: &Value, url: Option<&str>, extra: &[&str], mode: &str) -> Value {
    let root = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_snail"));
    cmd.args(["--workdir", root.path().to_str().unwrap(), "--mode", mode]);
    if let Some(url) = url {
        cmd.args(["--pg-url", url]);
    }
    let mut child = cmd
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(m.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    eprintln!("known-fix evaluation {:.3}s", start.elapsed().as_secs_f64());
    if mode == "quick" {
        assert!(start.elapsed().as_secs_f64() < 10.);
    }
    serde_json::from_slice(&std::fs::read(root.path().join("report.json")).unwrap()).unwrap()
}
fn rule<'a>(r: &'a Value, name: &str) -> &'a Value {
    r["known_fixes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["rule"] == name)
        .unwrap()
}
fn verified_candidate(r: &Value, id: &str) {
    let c = r["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap();
    assert_eq!(c["source"], "known-fix");
    let samples = c["measurements"]["samples_per_size"].as_array().unwrap();
    if c["measurements"]["post_timing_checks_passed"] == true {
        assert_eq!(samples.len(), 3, "{r:#}");
    }
    if samples.is_empty()
        || samples.iter().any(|n| n.as_u64().unwrap() < 3)
        || c["measurements"]["post_timing_checks_passed"] != true
    {
        assert_eq!(r["quick_budget_reached"], true, "{r:#}");
        assert_ne!(r["decision"]["winner"], id, "{r:#}");
        let reason = c["measurements"]["sampling_status"].as_str().unwrap_or("");
        assert!(
            reason.contains("budget")
                || r["decision"]["reason"]
                    .as_str()
                    .unwrap_or("")
                    .contains("budget"),
            "{r:#}"
        );
        return;
    }
    assert!(c["measurements"]["edge_cases_passed"].as_u64().unwrap() > 15);
    assert!(c["measurements"]["timed_calls_checked"].as_u64().unwrap() > 0);
    assert_eq!(c["measurements"]["post_timing_checks_passed"], true);
    assert!(samples.iter().all(|n| n.as_u64().unwrap() >= 3));
}
#[test]
fn deterministic_rule_preconditions_and_opt_out() {
    for name in ["await-loop", "batch-mock", "offset-keyset", "in-any"] {
        for skip in [false, true] {
            let mut p =
                snail::manifest::parse(&serde_json::to_vec(&example(name, skip)).unwrap()).unwrap();
            snail::known_fixes::generate(&mut p, snail::known_fixes::Switch::On);
            let r = p.known_fix_rules.iter().find(|r| r.rule == name).unwrap();
            assert_eq!(r.status, if skip { "skipped" } else { "applied" }, "{r:?}");
            if skip {
                assert!(r.reason.starts_with("skipped: "));
            }
        }
    }
}
#[test]
#[cfg(target_os = "macos")]
fn async_rules_win_and_dependency_loop_skips() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    eprintln!("known-fix TS tests: Node 24, sandbox, TZ=UTC+America/New_York");
    for name in ["await-loop", "batch-mock"] {
        let mut positive = example(name, false);
        if name == "await-loop" {
            positive["mocks"][0]["delay_ms"] = json!(2);
        }
        let r = run_mode(&positive, None, &[], "precise");
        assert_eq!(r["quick_budget_reached"], false);
        verified_candidate(&r, &format!("kf:{name}"));
        if name == "await-loop" {
            assert_eq!(r["decision"]["winner"], "kf:await-loop", "{r:#}");
        }
        let r = run(&example(name, true), None, &[]);
        assert_eq!(rule(&r, name)["status"], "skipped");
    }
    let r = run(
        &example("await-loop", false),
        None,
        &["--known-fixes", "off"],
    );
    assert!(r["candidates"].as_array().unwrap().is_empty());
    let mut m = example("await-loop", false);
    m["known_fixes"] = json!({"enabled":false});
    let r = run(&m, None, &[]);
    assert!(r["candidates"].as_array().unwrap().is_empty());
}
#[test]
#[cfg(target_os = "macos")]
fn readable_ts_paths_and_known_fix_label_have_no_trust() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let m = json!({"version":1,"language":"js","known_fixes":{"enabled":false},
        "original":{"entry":"f","code":"function f(x) {return {unit:'lbs', rows:[1,2,-0]};}"},
        "candidates":[{"id":"wrong-unit","source":"known-fix","code":"function f(x) {return {unit:'gal', rows:[1,2,-0]};}"},
        {"id":"wrong-zero","source":"known-fix","code":"function f(x) {return {unit:'lbs', rows:[1,2,0]};}"}],
        "inputs":{"cases":[{"args":[1]}],"types":[{"type":"number"}],"generated_sizes":[2,8,24]}});
    let r = run(&m, None, &[]);
    for (i, diagnostic) in [
        (0, "$.unit: expected \"lbs\", actual \"gal\""),
        (1, "$.rows[2]: expected -0, actual 0"),
    ] {
        let c = &r["candidates"][i];
        assert_eq!(c["status"], "failed");
        assert!(
            c["measurements"]["edge_cases_failed"][0]
                .as_str()
                .unwrap()
                .contains(diagnostic),
            "{c:#}"
        );
    }
    let mut m = m;
    m["original"]["code"] = json!("function f(x) {return {a:'x'.repeat(6000), unit:'lbs'};}");
    m["candidates"] = json!([{"id":"large","source":"known-fix","code":"function f(x) {return {a:'x'.repeat(6000), unit:'gal'};}"}]);
    let r = run(&m, None, &[]);
    assert!(
        r["candidates"][0]["measurements"]["edge_cases_failed"][0]
            .as_str()
            .unwrap()
            .contains("$.unit: expected \"lbs\", actual \"gal\"")
    );
    m["original"]["code"] = json!("function f(x) {return {unit:'lbs'};}");
    // The first input of calibration batch 1 for this seed is absent from
    // preflight. A fresh diagnostic actor can reproduce the mismatch from
    // that input alone, unlike a mismatch that depends on a warmed counter.
    m["inputs"]["seed"] = json!(42);
    m["candidates"] = json!([{"id":"late","source":"known-fix","code":"function f(x) {return {unit:x===-248829054.375?'gal':'lbs'};}"}]);
    let r = run(&m, None, &[]);
    let failure = r["candidates"][0]["measurements"]["edge_cases_failed"][0]
        .as_str()
        .unwrap();
    assert!(
        failure.contains("timed output/error/mock-call mismatch"),
        "{failure}"
    );
    assert!(
        failure.contains("$.unit: expected \"lbs\", actual \"gal\""),
        "{failure}"
    );
}
#[test]
fn sql_rules_win_reject_false_unique_claim_and_show_first_path() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP known-fix SQL suite: set SNAIL_TEST_PG_URL (Ubuntu CI runs it)");
        return;
    };
    eprintln!("known-fix SQL tests: disposable PostgreSQL; TZ=UTC; URL redacted");
    let root = tempfile::tempdir().unwrap();
    let template = format!("snail_tpl_known_fixes_{}", std::process::id());
    struct Cleanup(String, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = postgres::Client::connect(&self.0, postgres::NoTls)
                .unwrap()
                .batch_execute(&format!("DROP DATABASE IF EXISTS {}", self.1));
        }
    }
    let _cleanup = Cleanup(url.clone(), template.clone());
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            root.path().to_str().unwrap(),
            "--pg-url",
            &url,
            "pg-template",
            "--template",
            &template,
            "--from",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/examples/known-fixes/offset-keyset/fixture.sql"
            ),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let mut config: postgres::Config = url.parse().unwrap();
    config.dbname(&template);
    let mut db = config.connect(postgres::NoTls).unwrap();
    db.batch_execute("VACUUM ANALYZE records").unwrap();
    drop(db);
    for name in ["offset-keyset", "in-any"] {
        let mut m = example(name, false);
        m["postgres"]["template"] = json!(template);
        let r = run_mode(&m, Some(&url), &[], "precise");
        assert_eq!(r["quick_budget_reached"], false);
        verified_candidate(&r, &format!("kf:{name}"));
        let mut m = example(name, true);
        m["postgres"]["template"] = json!(template);
        let r = run(&m, Some(&url), &[]);
        assert_eq!(rule(&r, name)["status"], "skipped");
    }
    let mut m = example("offset-keyset", false);
    m["postgres"]["template"] = json!(template);
    m["original"]["code"] = json!(
        "SELECT id, payload FROM records ORDER BY payload LIMIT 10 OFFSET greatest(0, least($1, 18000))"
    );
    m["known_fixes"]["unique_keys"] = json!([{"table":"records","column":"payload"}]);
    let r = run(&m, Some(&url), &[]);
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert!(
        r["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("unique NOT NULL")
    );
    let mut m = example("offset-keyset", false);
    m["postgres"]["template"] = json!(template);
    m["known_fixes"] = json!({"enabled":false});
    m["original"]["code"] = json!("SELECT NULL::int AS total WHERE $1 IS NOT NULL");
    m["candidates"] = json!([{"id":"wrong","source":"known-fix","code":"SELECT 0::int AS total WHERE $1 IS NOT NULL"}]);
    let r = run(&m, Some(&url), &[]);
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert!(
        r["candidates"][0]["measurements"]["edge_cases_failed"][0]
            .as_str()
            .unwrap()
            .contains("$.rows[0].total: expected NULL, actual 0")
    );
    // Fixed-position IN arguments are packed in order, including SQL NULLs;
    // the resulting code and report explicitly name the changed binding.
    let mut m = example("in-any", false);
    m["postgres"]["template"] = json!(template);
    m["original"]["code"] = json!("SELECT 2 IN ($1,$2) AS present");
    m["inputs"]["cases"] = json!([{"args":[2,null]},{"args":[null,3]}]);
    m["postgres"]["parameters"] = json!([{"type":"nullable","items":{"type":"int"}},{"type":"nullable","items":{"type":"int"}}]);
    m["postgres"]["scales"] = json!([{"size":1,"args":[1,2],"jitter":[1,1]},{"size":2,"args":[2,3],"jitter":[1,1]},{"size":3,"args":[3,4],"jitter":[1,1]}]);
    let r = run(&m, Some(&url), &[]);
    let c = &r["candidates"][0];
    assert_ne!(c["status"], "failed", "{c:#}");
    assert!(c["parameter_binding"].as_str().unwrap().contains("array"));
    assert_eq!(c["measurements"]["post_timing_checks_passed"], true);
    keyset_row_contracts(&url, &template, root.path());
}

fn keyset_row_contracts(url: &str, template: &str, workdir: &std::path::Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            workdir.to_str().unwrap(),
            "--pg-url",
            url,
            "pg-template",
            "--template",
            template,
            "--from",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/examples/known-fixes/keyset-row-compare/fixture.sql"
            ),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // Observed predicate equality, even with NULL data, is not a substitute
    // for the declared NOT NULL schema contract.
    let mut config: postgres::Config = url.parse().unwrap();
    config.dbname(template);
    let mut db = config.connect(postgres::NoTls).unwrap();
    let unequal: i64 = db.query_one(
        "SELECT count(*) FROM page_entries WHERE (a > 60 OR (a = 60 AND optional_key > 500)) IS DISTINCT FROM ((a, optional_key) > (60, 500))", &[]
    ).unwrap().get(0);
    assert_eq!(unequal, 0);
    let nulls: i64 = db
        .query_one(
            "SELECT count(*) FROM page_entries WHERE optional_key IS NULL",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(nulls > 0);
    drop(db);
    let mut m = example("keyset-row-compare", false);
    m["postgres"]["template"] = json!(template);
    let r = run_mode(&m, Some(url), &[], "precise");
    assert_eq!(rule(&r, "keyset-row-compare")["status"], "applied", "{r:#}");
    assert_eq!(r["decision"]["winner"], "kf:keyset-row-compare", "{r:#}");
    verified_candidate(&r, "kf:keyset-row-compare");
    for measurements in [
        &r["original_measurements"],
        &r["candidates"][0]["measurements"],
    ] {
        let samples = measurements["samples_per_size"].as_array().unwrap();
        assert_eq!(samples.len(), 3);
        assert!(samples.iter().all(|n| n.as_u64().unwrap() >= 8));
        assert_eq!(measurements["post_timing_checks_passed"], true);
    }
    for (code, reason) in [
        (
            "SELECT a, b FROM page_entries WHERE a > $1 OR (a = $1 AND b < $2) ORDER BY a, b DESC LIMIT 20",
            "same direction",
        ),
        (
            "SELECT a, b FROM page_entries WHERE a > $1 OR (a = $1 AND b > $2) ORDER BY b, a LIMIT 20",
            "ORDER BY",
        ),
        (
            "SELECT a, b FROM page_entries WHERE a > $1 OR (a = $1 AND b > $2) ORDER BY a DESC, b DESC LIMIT 20",
            "ORDER BY",
        ),
        (
            "SELECT a, b FROM page_entries WHERE a >= $1 OR (a = $1 AND b > $2) ORDER BY a, b LIMIT 20",
            "strict prefix",
        ),
        (
            "SELECT a, optional_key FROM page_entries WHERE a > $1 OR (a = $1 AND optional_key > $2) ORDER BY a, optional_key LIMIT 20",
            "NOT NULL",
        ),
    ] {
        m["original"]["code"] = json!(code);
        let r = run(&m, Some(url), &[]);
        let entry = rule(&r, "keyset-row-compare");
        assert_eq!(entry["status"], "skipped", "{r:#}");
        assert!(
            entry["reason"].as_str().unwrap().contains(reason),
            "{entry:#}"
        );
        assert!(entry["candidate_id"].is_null());
        assert_ne!(r["decision"]["winner"], "kf:keyset-row-compare");
        for c in r["candidates"].as_array().unwrap() {
            assert_eq!(c["status"], "skipped");
            assert_eq!(c["measurements"]["timed_calls_checked"], 0);
            assert_eq!(c["measurements"]["post_timing_checks_passed"], false);
        }
    }
    for code in [
        "SELECT a,b FROM page_entries WHERE $1 < a OR ($1 = a AND $2 <= b) ORDER BY a,b LIMIT 20",
        "SELECT a,b FROM page_entries WHERE a < $1 OR (a = $1 AND b < $2) ORDER BY a DESC,b DESC LIMIT 20",
        "SELECT a,b FROM page_entries WHERE $1 > a OR ($1 = a AND $2 >= b) ORDER BY a DESC,b DESC LIMIT 20",
    ] {
        m["original"]["code"] = json!(code);
        let r = run(&m, Some(url), &[]);
        assert_eq!(rule(&r, "keyset-row-compare")["status"], "applied");
        verified_candidate(&r, "kf:keyset-row-compare");
        assert!(
            r["candidates"][0]["measurements"]["edge_cases_failed"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{r:#}"
        );
    }
    m["postgres"]["parameters"] = json!([{"type":"int"},{"type":"int"},{"type":"int"}]);
    m["inputs"]["cases"] = json!([{"args":[60,500,3]}]);
    for scale in m["postgres"]["scales"].as_array_mut().unwrap() {
        scale["args"].as_array_mut().unwrap().push(json!(3));
        scale["jitter"].as_array_mut().unwrap().push(json!(1));
    }
    for code in [
        "SELECT a,b,c FROM page_entries WHERE a > $1 OR (a = $1 AND (b > $2 OR (b = $2 AND c >= $3))) ORDER BY a,b,c LIMIT 20",
        "SELECT a,b,c FROM page_entries WHERE $1 > a OR ($1 = a AND $2 > b) OR ($1 = a AND $2 = b AND $3 >= c) ORDER BY a DESC,b DESC,c DESC LIMIT 20",
    ] {
        m["original"]["code"] = json!(code);
        let r = run(&m, Some(url), &[]);
        assert_eq!(rule(&r, "keyset-row-compare")["status"], "applied");
        verified_candidate(&r, "kf:keyset-row-compare");
        assert!(
            r["candidates"][0]["measurements"]["edge_cases_failed"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{r:#}"
        );
    }
    // Even observed equality on data containing NULL cannot authorize a rule
    // whose schema precondition is absent. Nullable cursor inputs alone are OK.
    m = example("keyset-row-compare", false);
    m["postgres"]["template"] = json!(template);
    m["postgres"]["parameters"] = json!([
        {"type":"nullable","items":{"type":"int"}},
        {"type":"nullable","items":{"type":"int"}}
    ]);
    m["inputs"]["cases"] = json!([{"args":[null,1]}, {"args":[60,null]}, {"args":[null,null]}]);
    let r = run(&m, Some(url), &[]);
    verified_candidate(&r, "kf:keyset-row-compare");
    m["original"]["code"] = json!(
        "SELECT a, optional_key FROM page_entries WHERE a > $1 OR (a = $1 AND optional_key > $2) ORDER BY a, optional_key LIMIT 20"
    );
    let r = run(&m, Some(url), &[]);
    assert_eq!(rule(&r, "keyset-row-compare")["status"], "skipped");
    assert!(
        rule(&r, "keyset-row-compare")["reason"]
            .as_str()
            .unwrap()
            .contains("NOT NULL")
    );
}

#[test]
fn completed_known_fix_helper_rejects_a_planted_missing_size_winner() {
    let report = json!({"quick_budget_reached":false,"decision":{"winner":"kf:await-loop"},"candidates":[{"id":"kf:await-loop","source":"known-fix","status":"passed","measurements":{"samples_per_size":[3],"post_timing_checks_passed":true,"edge_cases_passed":101,"timed_calls_checked":1}}]});
    assert!(std::panic::catch_unwind(|| verified_candidate(&report, "kf:await-loop")).is_err());
}

#[test]
fn known_fix_budget_helper_refuses_an_unverified_winner() {
    let mut report = json!({"quick_budget_reached":true,"decision":{"winner":"original","reason":"budget"},"candidates":[{"id":"kf:await-loop","source":"known-fix","measurements":{"samples_per_size":[1,1,1],"post_timing_checks_passed":false,"sampling_status":"quick budget reached"}}]});
    verified_candidate(&report, "kf:await-loop");
    report["decision"]["winner"] = json!("kf:await-loop");
    assert!(std::panic::catch_unwind(|| verified_candidate(&report, "kf:await-loop")).is_err());
}
