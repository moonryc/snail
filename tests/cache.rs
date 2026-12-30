//! Cache contract: current checks are mandatory; only precise timing summaries travel.
use serde_json::{Value, json};
use snail::{Mode, cache, manifest};
use std::{fs, time::Instant};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[cfg(target_os = "macos")]
#[path = "support/cached_timing.rs"]
mod cached_timing;

#[cfg(target_os = "macos")]
#[path = "support/timing_trace.rs"]
mod timing_trace;

fn manifest_value() -> Value {
    json!({"version":1,"language":"js","known_fixes":{"enabled":false},
        "original":{"entry":"f","code":"function f(x) { /* CODE_SENTINEL_91ab */ let y=0; for(let i=0;i<10000;i++) y+=i; return x*x+y; }"},
        "candidates":[{"id":"same","source":"agent","code":"function f(x) { let y=0; for(let i=0;i<10000;i++) y+=i; return x*x+y; }"}],
        "inputs":{"seed":42,"cases":[{"args":[2]}],"types":[{"type":"number","domain":"integer"}],"generated_sizes":[2,8,24]}})
}
#[test]
fn every_key_dependency_invalidates_and_candidate_changes_are_local() {
    let v = manifest_value();
    let key = |v: &Value, runtime: &str, data: Option<&str>, mode| {
        cache::keys(
            &manifest::parse(&serde_json::to_vec(v).unwrap()).unwrap(),
            runtime,
            data,
            mode,
        )
    };
    let base = key(&v, "v24.0.0", None, Mode::Precise);
    let edits = [
        ("/original/code", json!("function f(x) { return x+x; }")),
        ("/original/entry", json!("g")),
        ("/inputs/seed", json!(43)),
        ("/inputs/cases/0/args/0", json!(3)),
        ("/inputs/types/0/domain", json!("finite")),
        ("/inputs/generated_sizes", json!([3, 9, 27])),
    ];
    for (path, value) in edits {
        let mut changed = v.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert_ne!(
            base,
            key(&changed, "v24.0.0", None, Mode::Precise),
            "{path}"
        );
    }
    let mut changed = v.clone();
    changed["thresholds"] = json!({"min_relative_gain":0.2});
    assert_ne!(base, key(&changed, "v24.0.0", None, Mode::Precise));
    changed = v.clone();
    changed["mocks"] = json!([{"name":"dep","returns":5,"asynchronous":true}]);
    assert_ne!(base, key(&changed, "v24.0.0", None, Mode::Precise));
    assert_ne!(base, key(&v, "v24.1.0", None, Mode::Precise));
    assert_ne!(
        base,
        key(&v, "v24.0.0", Some("new data fingerprint"), Mode::Precise)
    );
    assert_ne!(base, key(&v, "v24.0.0", None, Mode::Quick));
    changed = v.clone();
    changed["candidates"][0]["code"] = json!("function f(x) { return x+x; }");
    let changed = key(&changed, "v24.0.0", None, Mode::Precise);
    assert_eq!(base[0], changed[0]);
    assert_ne!(base[1], changed[1]);
}
#[cfg(target_os = "macos")]
fn run(dir: &std::path::Path, m: &Value, mode: &str, flags: &[&str]) -> Value {
    run_url(dir, m, mode, flags, None)
}
// Opt-in CI evidence for bounded DROP failures. No query text/source/URL is
// retained: only wait events, blockers and backend lifecycle metadata.
struct CleanupObserver {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<Vec<String>>,
}
impl CleanupObserver {
    fn start(url: Option<&str>) -> Option<Self> {
        std::env::var_os("SNAIL_TEST_PG_DIAGNOSTICS")?;
        let url = url?.to_owned();
        let (stop, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) else {
                return Vec::new();
            };
            let _ = client.batch_execute(
                "SET statement_timeout='100ms'; SET application_name='snail-cleanup-observer'",
            );
            let mut notes = Vec::new();
            while matches!(
                rx.recv_timeout(std::time::Duration::from_millis(20)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                if let Ok(rows)=client.query("SELECT a.pid,coalesce(a.wait_event_type,''),coalesce(a.wait_event,''),pg_blocking_pids(a.pid)::text,coalesce((SELECT string_agg(concat(b.pid,':',b.backend_type,':',b.state,':',b.wait_event),'|') FROM pg_stat_activity b WHERE b.datname=substring(a.query from 'snail_run_[0-9]+_[0-9]+')),'') FROM pg_stat_activity a WHERE a.pid<>pg_backend_pid() AND a.state='active' AND a.query LIKE 'DROP DATABASE IF EXISTS \"snail_run_%'",&[]) {
                    for r in rows {
                        let note=format!("pid={} wait={}/{} blockers={} clone-backends={}",r.get::<_,i32>(0),r.get::<_,String>(1),r.get::<_,String>(2),r.get::<_,String>(3),r.get::<_,String>(4));
                        if notes.last()!=Some(&note) {notes.push(note);if notes.len()>16 {notes.remove(0);}}
                    }
                }
            }
            notes
        });
        Some(Self { stop, thread })
    }
    fn finish(self) -> Vec<String> {
        let _ = self.stop.send(());
        self.thread.join().unwrap()
    }
}
fn run_url(
    dir: &std::path::Path,
    m: &Value,
    mode: &str,
    flags: &[&str],
    url: Option<&str>,
) -> Value {
    let start = Instant::now();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_snail"));
    if let Some(url) = url {
        cmd.args(["--pg-url", url]);
    }
    let observer = CleanupObserver::start(url);
    let mut c = cmd
        .args(["--workdir", dir.to_str().unwrap(), "--mode", mode])
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(m.to_string().as_bytes())
        .unwrap();
    let o = c.wait_with_output().unwrap();
    let observed = observer.map(CleanupObserver::finish).unwrap_or_default();
    if !o.status.success() {
        eprintln!("DROP lifecycle observations: {observed:?}");
    }
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    eprintln!(
        "cache contract {mode} {flags:?}: {:.3}s",
        start.elapsed().as_secs_f64()
    );
    if mode == "quick" {
        assert!(start.elapsed().as_secs_f64() < 10.);
    }
    serde_json::from_slice(&fs::read(dir.join("report.json")).unwrap()).unwrap()
}
#[test]
#[cfg(target_os = "macos")]
fn precise_to_quick_cache_corruption_flags_and_current_checks() {
    let dir = tempfile::tempdir().unwrap();
    let m = manifest_value();
    let precise = run(dir.path(), &m, "precise", &[]);
    assert_eq!(precise["original_measurements"]["from_cache"], false);
    let cached = run(dir.path(), &m, "quick", &[]);
    assert_eq!(cached["original_measurements"]["from_cache"], true);
    assert_eq!(cached["candidates"][0]["measurements"]["from_cache"], true);
    assert_eq!(
        cached["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert!(
        cached["original_measurements"]["sampling_status"]
            .as_str()
            .unwrap()
            .contains("from cache")
    );
    assert_eq!(cached["exploratory"], true);
    for file in fs::read_dir(dir.path().join("cache")).unwrap().flatten() {
        let data = fs::read_to_string(file.path()).unwrap();
        assert!(!data.contains("CODE_SENTINEL_91ab"));
        assert!(!data.contains("function"));
        assert!(!data.contains("return"));
    }
    let mut changed = m.clone();
    changed["candidates"][0]["code"] = json!(format!(
        "{}\n/* revised */",
        m["candidates"][0]["code"].as_str().unwrap()
    ));
    let mixed = run(dir.path(), &changed, "quick", &[]);
    assert_eq!(mixed["original_measurements"]["from_cache"], true);
    assert_eq!(mixed["candidates"][0]["measurements"]["from_cache"], false);
    assert_eq!(
        mixed["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    let fresh = run(dir.path(), &m, "precise", &[]);
    assert_eq!(fresh["original_measurements"]["from_cache"], false);
    let explicit = run(dir.path(), &m, "precise", &["--cache-timings"]);
    assert_eq!(explicit["original_measurements"]["from_cache"], true);
    let bypass = run(dir.path(), &m, "quick", &["--no-cache"]);
    assert_eq!(bypass["original_measurements"]["from_cache"], false);
    // A changed candidate does not invalidate the original's precise timings.
    let mut wrong = m.clone();
    wrong["candidates"][0]["code"] = json!("function f(x) { return x+1; }");
    let miss = run(dir.path(), &wrong, "quick", &[]);
    assert_eq!(miss["original_measurements"]["from_cache"], true);
    assert_eq!(miss["candidates"][0]["status"], "failed");
    assert_eq!(miss["candidates"][0]["measurements"]["from_cache"], false);
    let runtime = precise["runtime_versions"]["detected_node"]
        .as_str()
        .unwrap();
    let keys = cache::keys(
        &manifest::parse(&serde_json::to_vec(&m).unwrap()).unwrap(),
        runtime,
        None,
        Mode::Precise,
    );
    for key in &keys {
        fs::write(
            dir.path().join("cache").join(format!("{key}.json")),
            "corrupt",
        )
        .unwrap();
    }
    let rewrite = run(dir.path(), &m, "precise", &["--cache-timings"]);
    assert_eq!(rewrite["original_measurements"]["from_cache"], false);
    for key in keys {
        let _: Value = serde_json::from_slice(
            &fs::read(dir.path().join("cache").join(format!("{key}.json"))).unwrap(),
        )
        .unwrap();
    }
    let clear = run(dir.path(), &m, "quick", &["--clear-cache", "--no-cache"]);
    assert_eq!(clear["original_measurements"]["from_cache"], false);
    assert_eq!(fs::read_dir(dir.path().join("cache")).unwrap().count(), 0);
}
#[test]
#[cfg(unix)]
fn cache_symlink_is_never_followed() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), dir.path().join("cache")).unwrap();
    let workspace = snail::report::Workspace::create(dir.path()).unwrap();
    cache::clear(&workspace);
    let p = manifest::parse(&serde_json::to_vec(&manifest_value()).unwrap()).unwrap();
    let context = cache::Context {
        workspace: &workspace,
        options: cache::Options::default(),
        start: Instant::now(),
    };
    let session = cache::Session::new(Some(&context), &p, "v24", None, Mode::Quick);
    assert!(!session.hit(0));
    session.store(&snail::report::Report::step1(&p, Mode::Quick));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn lru_cap_removes_oldest_owned_entries_only() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = snail::report::Workspace::create(dir.path()).unwrap();
    let p = manifest::parse(&serde_json::to_vec(&manifest_value()).unwrap()).unwrap();
    let context = cache::Context {
        workspace: &workspace,
        options: cache::Options::default(),
        start: Instant::now(),
    };
    let session = cache::Session::new(Some(&context), &p, "v24", None, Mode::Quick);
    let root = dir.path().join("cache");
    for i in 0..cache::CAP + 1 {
        fs::write(root.join(format!("{i:064x}.json")), "corrupt").unwrap();
    }
    let oldest = root.join(format!("{:064x}.json", 0));
    fs::OpenOptions::new()
        .write(true)
        .open(&oldest)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    fs::write(root.join("caller-owned.txt"), "preserve").unwrap();
    session.store(&snail::report::Report::step1(&p, Mode::Quick));
    assert!(!oldest.exists());
    assert!(root.join("caller-owned.txt").exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), cache::CAP + 1);
}

#[test]
fn sql_cache_invalidates_on_template_data_change() {
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP cache SQL fixture: set SNAIL_TEST_PG_URL");
        return;
    };
    let template = format!("snail_tpl_cache_{}", std::process::id());
    struct Cleanup(String, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = postgres::Client::connect(&self.0, postgres::NoTls)
                .unwrap()
                .batch_execute(&format!("DROP DATABASE IF EXISTS {}", self.1));
        }
    }
    let _cleanup = Cleanup(url.clone(), template.clone());
    snail::sql::refresh_template(&url,&template,"CREATE TABLE records(id int PRIMARY KEY) WITH (autovacuum_enabled=false); INSERT INTO records SELECT generate_series(1,100000)").unwrap();
    let m = json!({"version":1,"language":"sql","known_fixes":{"enabled":false},
        "thresholds":{"min_relative_gain":0.99,"min_absolute_gain_us":1.0},
        "original":{"code":"SELECT sum(id) FROM records WHERE id > $1"},
        "candidates":[{"id":"same","source":"agent","code":"SELECT sum(id + 0) FROM records WHERE id > $1"}],
        "inputs":{"seed":42,"cases":[{"args":[0]}]},
        "postgres":{"template":template,"parameters":[{"type":"int"}],"scales":[
            {"size":1,"args":[0],"jitter":[1]},{"size":2,"args":[10],"jitter":[1]},{"size":3,"args":[50],"jitter":[1]}]}});
    let dir = tempfile::tempdir().unwrap();
    let precise = run_url(dir.path(), &m, "precise", &[], Some(&url));
    assert_eq!(
        precise["original_measurements"]["post_timing_checks_passed"],
        true
    );
    let hit = run_url(dir.path(), &m, "quick", &[], Some(&url));
    assert_eq!(hit["original_measurements"]["from_cache"], true);
    assert_eq!(hit["candidates"][0]["measurements"]["from_cache"], true);
    // A plausible edited candidate entry must not authorize a SQL winner either.
    let mut changed = false;
    for file in fs::read_dir(dir.path().join("cache")).unwrap().flatten() {
        let mut entry: Value = serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
        if entry["timings"] == precise["candidates"][0]["measurements"]["timings_per_size"] {
            for t in entry["timings"].as_array_mut().unwrap() {
                t["median_us"] = json!(0.001);
                t["confidence_us"] = json!({"lower":0.001,"upper":0.001});
            }
            fs::write(file.path(), serde_json::to_vec(&entry).unwrap()).unwrap();
            changed = true;
        }
    }
    assert!(changed, "edited the candidate's precise entry");
    let forged = run_url(dir.path(), &m, "quick", &[], Some(&url));
    assert_eq!(forged["decision"]["winner"], "original", "{forged:#}");
    assert_eq!(
        forged["candidates"][0]["timings"],
        "cached (unconfirmed, not selected)"
    );
    assert_eq!(
        forged["candidates"][0]["measurements"]["cache_confirmation"]["confirmed"], false,
        "{forged:#}"
    );
    assert_eq!(
        forged["candidates"][0]["not_selected_reason"],
        "not selected: unconfirmed cached timing"
    );
    snail::sql::refresh_template(&url, &template, "INSERT INTO records VALUES (100001)").unwrap();
    let miss = run_url(dir.path(), &m, "quick", &[], Some(&url));
    assert_eq!(miss["original_measurements"]["from_cache"], false);
    assert_eq!(
        miss["original_measurements"]["post_timing_checks_passed"],
        true
    );
    for file in fs::read_dir(dir.path().join("cache")).unwrap().flatten() {
        let data = fs::read_to_string(file.path()).unwrap();
        assert!(!data.contains("records"));
        assert!(!data.contains("SELECT"));
        assert!(!data.contains(&template));
    }
}

#[test]
#[cfg(target_os = "macos")]
fn quick_budget_never_skips_required_checks_to_emit_a_winner() {
    let mut m: Value = serde_json::from_slice(
        &fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/known-fixes/await-loop/manifest.json"
        ))
        .unwrap(),
    )
    .unwrap();
    m["known_fixes"] = json!({"enabled":false});
    m["candidates"] = Value::Array(
        (0..16)
            .map(
                |i| json!({"id":format!("same-{i}"),"source":"agent","code":m["original"]["code"]}),
            )
            .collect(),
    );
    let dir = tempfile::tempdir().unwrap();
    let r = run(dir.path(), &m, "quick", &["--no-cache"]);
    assert_eq!(r["quick_budget_reached"], true);
    assert_eq!(r["decision"]["winner"], "original");
    assert!(
        r["decision"]["reason"]
            .as_str()
            .unwrap()
            .contains("quick budget reached")
    );
    assert_eq!(
        r["original_measurements"]["post_timing_checks_passed"],
        false
    );
}

#[test]
#[cfg(target_os = "macos")]
fn edited_precise_cache_cannot_crown_a_slower_correct_rewrite() {
    // PR-6 proof 04_slow_single_entry_tampered: correct but about 20x slower.
    let mut m = manifest_value();
    m["original"]["code"] =
        json!("function f(x){let y=0;for(let i=0;i<10000;i++)y+=i;return x*x+y;}");
    m["candidates"][0]["id"] = json!("rewrite");
    m["candidates"][0]["code"] = json!(
        "function f(x){let y=0;for(let j=0;j<20;j++)for(let i=0;i<10000;i++)y+=i;return x*x+y/20;}"
    );
    let dir = tempfile::tempdir().unwrap();
    let precise = run(dir.path(), &m, "precise", &[]);
    assert_eq!(precise["decision"]["winner"], "original");
    let keys = cache::keys(
        &manifest::parse(&serde_json::to_vec(&m).unwrap()).unwrap(),
        precise["runtime_versions"]["detected_node"]
            .as_str()
            .unwrap(),
        None,
        Mode::Precise,
    );
    let tamper = |key: &str, median: f64| {
        let path = dir.path().join("cache").join(format!("{key}.json"));
        let mut entry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for t in entry["timings"].as_array_mut().unwrap() {
            t["median_us"] = json!(median);
            t["confidence_us"] = json!({"lower":median,"upper":median});
        }
        fs::write(path, serde_json::to_vec(&entry).unwrap()).unwrap();
    };
    let loser = run(dir.path(), &m, "quick", &[]);
    assert!(
        loser["candidates"][0]["not_selected_reason"]
            .as_str()
            .unwrap()
            .contains("slower"),
        "{loser}"
    );
    assert!(loser["candidates"][0]["measurements"]["cache_confirmation"].is_null());
    tamper(&keys[1], 0.001);
    let hit = run(dir.path(), &m, "quick", &[]);
    assert_ne!(hit["decision"]["winner"], "rewrite", "{hit:#}");
    assert_eq!(
        hit["candidates"][0]["timings"],
        "cached (unconfirmed, not selected)"
    );
    assert_eq!(
        hit["candidates"][0]["not_selected_reason"],
        "not selected: unconfirmed cached timing"
    );
    assert_eq!(
        hit["candidates"][0]["measurements"]["cache_confirmation"]["confirmed"],
        false
    );
    assert!(
        hit["candidates"][0]["measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            > 0
    );
    // A forged baseline also cannot crown a freshly measured (cache-miss) rewrite.
    tamper(&keys[0], 100000.0);
    m["candidates"][0]["code"] = json!(format!(
        "{} /* changed */",
        m["candidates"][0]["code"].as_str().unwrap()
    ));
    let mixed = run(dir.path(), &m, "quick", &["--timing-trace"]);
    assert_eq!(mixed["original_measurements"]["from_cache"], true);
    assert_eq!(mixed["candidates"][0]["measurements"]["from_cache"], false);
    assert_eq!(mixed["decision"]["winner"], "original", "{mixed:#}");
    assert_confirmation_trace(&mixed, false);
    let original = timing_trace::actor(&mixed, "primary", None, 0);
    let rewrite = timing_trace::actor(&mixed, "primary", None, 1);
    // A retained original still calibrates the uncached rewrite's batch size,
    // but only the rewrite enters primary measurement after the warmups.
    for operation in ["prepare", "sample"] {
        assert_eq!(timing_trace::count(original, operation), 2, "{original}");
        assert!(timing_trace::count(rewrite, operation) > 2, "{rewrite}");
    }
    assert_eq!(
        mixed["candidates"][0]["not_selected_reason"],
        "not selected: unconfirmed cached timing"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn inflated_original_cache_nominates_equal_javascript_but_fresh_pairs_reject_it() {
    let mut m = manifest_value();
    m["inputs"]["cases"] = json!([{"args":[[2]]}]);
    m["inputs"]["types"] = json!([{"type":"array","items":{"type":"number","domain":"integer"}}]);
    let original =
        "function f(xs){let total=0;for(let i=0;i<10000;i++)total+=i;return xs.length+total;}";
    m["original"]["code"] = json!(original);
    // A renamed local exercises timing selection, unlike a comment-only copy.
    m["candidates"][0]["code"] = json!(original.replace("total", "sum"));
    let dir = tempfile::tempdir().unwrap();
    let seed = run(dir.path(), &m, "precise", &[]);
    assert_eq!(seed["decision"]["winner"], "original", "{seed:#}");
    cached_timing::inflate_original(dir.path(), &seed, &[2, 8, 24]);
    let report = run(
        dir.path(),
        &m,
        "precise",
        &["--cache-timings", "--timing-trace"],
    );
    cached_timing::rejected_fresh_finalist(&report, &[2, 8, 24]);
    assert_confirmation_trace(&report, false);
}

#[test]
#[cfg(target_os = "macos")]
fn stale_smaller_size_cache_cannot_hide_a_fresh_javascript_regression() {
    let mut m = manifest_value();
    m["inputs"]["cases"] = json!([{"args":[[2]]}]);
    m["inputs"]["types"] = json!([{"type":"array","items":{"type":"number","domain":"integer"}}]);
    // For these even loop counts the checksum's parity stays the same. The
    // work changes with input length, not the number of earlier calls.
    let code = "function f(xs){let x=xs.length;const rounds=x<16?SMALL:LARGE;for(let i=0;i<rounds;i++)x=(Math.imul(x,1664525)+1013904223)|0;return xs.length+(x&1);}";
    m["original"]["code"] = json!(code.replace("SMALL", "2000").replace("LARGE", "40000"));
    m["candidates"][0]["code"] = json!(code.replace("SMALL", "40000").replace("LARGE", "2000"));
    let dir = tempfile::tempdir().unwrap();
    let seed = run(dir.path(), &m, "precise", &[]);
    assert_eq!(seed["decision"]["winner"], "original", "{seed:#}");
    assert!(
        seed["candidates"][0]["not_selected_reason"]
            .as_str()
            .unwrap()
            .starts_with("regression at size "),
        "{seed:#}"
    );
    cached_timing::inflate_original(dir.path(), &seed, &[2, 8]);
    let report = run(dir.path(), &m, "precise", &["--cache-timings"]);
    let proof = cached_timing::rejected_fresh_finalist(&report, &[2, 8, 24]);
    let lower = proof["original"]["confidence_us"]["lower"]
        .as_f64()
        .unwrap();
    let upper = proof["candidate"]["confidence_us"]["upper"]
        .as_f64()
        .unwrap();
    assert!(lower - upper >= 1.0_f64.max(lower * 0.1), "{proof:#}");
    let reason = proof["reason"].as_str().unwrap();
    let regression = proof["smaller_sizes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|size| {
            let n = size["size"].as_u64().unwrap();
            reason.starts_with(&format!("regression at size {n}:"))
        })
        .expect("expected a freshly measured smaller-size regression");
    assert!(regression["samples"].as_u64().unwrap() >= 8, "{proof:#}");
    let original = regression["original"]["median_us"].as_f64().unwrap();
    let rewrite = regression["candidate"]["median_us"].as_f64().unwrap();
    assert!(
        rewrite - original > 1.0_f64.max(original * 0.05),
        "{proof:#}"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn cached_winner_report_distinguishes_fresh_confirmation() {
    let mut m = manifest_value();
    m["original"]["code"] = json!(
        "function f(x){let y=0;for(let j=0;j<20;j++)for(let i=0;i<10000;i++)y+=i;return x*x+y/20;}"
    );
    m["candidates"][0]["code"] =
        json!("function f(x){let y=0;for(let i=0;i<10000;i++)y+=i;return x*x+y;}");
    let dir = tempfile::tempdir().unwrap();
    let measured = run(dir.path(), &m, "precise", &[]);
    let hit = run(dir.path(), &m, "quick", &["--timing-trace"]);
    assert_eq!(hit["decision"]["winner"], "same", "{hit:#}");
    assert_confirmation_trace(&hit, true);
    assert_eq!(hit["original_measurements"]["from_cache"], true);
    assert_eq!(hit["candidates"][0]["measurements"]["from_cache"], true);
    for variant in [0, 1] {
        let primary = timing_trace::actor(&hit, "primary", None, variant);
        assert_eq!(primary["events"], 2, "{primary}");
        assert_eq!(timing_trace::count(primary, "check"), 2, "{primary}");
    }
    assert_eq!(hit["execution"]["calibrated_iterations_per_size"][0], 8);
    assert!(
        hit["candidates"][0]["measurements"]["cache_confirmation"]["calibrated_iterations_per_size"]
            [0]
        .as_u64()
        .unwrap() > 8,
        "fresh confirmation must calibrate rather than sample eight calls: {hit:#}"
    );
    assert_eq!(
        hit["candidates"][0]["measurements"]["cache_confirmation"]["confirmed"],
        true
    );
    assert_eq!(
        hit["candidates"][0]["measurements"]["cache_confirmation"]["samples"],
        3
    );
    assert_eq!(measured["candidates"][0]["timings"], "measured");
    assert_eq!(hit["candidates"][0]["timings"], "cached (confirmed)");
    let path = dir.path().join("cache");
    for entry in fs::read_dir(path).unwrap().flatten() {
        let text = fs::read_to_string(entry.path()).unwrap();
        assert!(!text.contains("cache_confirmation"));
        assert!(!text.contains("timing_trace"));
    }
    let precise_hit = run(dir.path(), &m, "precise", &["--cache-timings"]);
    assert_eq!(precise_hit["decision"]["winner"], "same", "{precise_hit:#}");
    assert_eq!(
        precise_hit["candidates"][0]["measurements"]["cache_confirmation"]["confirmed"], true,
        "{precise_hit:#}"
    );
    assert!(
        precise_hit["candidates"][0]["measurements"]["cache_confirmation"]["samples"]
            .as_u64()
            .unwrap()
            >= 8,
        "{precise_hit:#}"
    );
}

#[cfg(target_os = "macos")]
fn assert_confirmation_trace(report: &Value, confirmed: bool) {
    let measurements = &report["candidates"][0]["measurements"];
    assert_eq!(measurements["cache_confirmation"]["confirmed"], confirmed);
    assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
    assert_eq!(
        report["original_measurements"]["post_timing_checks_passed"], true,
        "{report}"
    );
    let original = timing_trace::actor(report, "confirmation", Some(1), 0);
    let rewrite = timing_trace::actor(report, "confirmation", Some(1), 1);
    let batches = timing_trace::assert_measured_pair(original, rewrite, false);
    let confirmation = &measurements["cache_confirmation"];
    let smaller = confirmation["smaller_sizes"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    assert_eq!(
        smaller.len() + 1,
        measurements["timings_per_size"].as_array().unwrap().len()
    );
    let expected_batches: u64 = smaller
        .iter()
        .chain(std::iter::once(confirmation))
        .map(|size| 2 + size["samples"].as_u64().unwrap())
        .sum();
    assert_eq!(batches, expected_batches);
    let oracle = timing_trace::actor(report, "oracle", Some(1), 0);
    assert_eq!(timing_trace::count(oracle, "oracle"), batches, "{oracle}");
    assert_eq!(timing_trace::count(oracle, "check"), 1, "{oracle}");
    assert_eq!(oracle["events"], 1 + batches, "{oracle}");
}
