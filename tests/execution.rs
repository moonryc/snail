#![cfg(target_os = "macos")]
// Self-written, public toy functions only. All application writes stay in work.
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::Instant;
static EVALUATION: Mutex<()> = Mutex::new(());

use serde_json::{Value, json};

fn manifest(original: &str, candidates: &[&str], types: Value) -> Value {
    json!({"version":1,"language":"js","original":{"code":original,"entry":"f"},
        "candidates":candidates.iter().enumerate().map(|(i, code)| json!({"id":format!("c{i}"),"code":code,"source":"agent"})).collect::<Vec<_>>(),
        "inputs":{"cases":[],"types":types,"generated_sizes":[16,64,256],"seed":42}})
}
fn invoke(root: &Path, input: &Value, mode: &str) -> Output {
    let _serial = EVALUATION.lock().unwrap();
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            root.join("work").to_str().unwrap(),
            "--mode",
            mode,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("SNAIL_TEST_SECRET", "must-not-be-inherited")
        .env("NODE_OPTIONS", "--trace-warnings")
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    if mode == "quick" {
        assert!(
            start.elapsed().as_secs_f64() < 10.0,
            "quick wall time exceeded 10 seconds"
        );
    }
    output
}
fn run(root: &Path, input: &Value) -> (Output, Value) {
    run_mode(root, input, "quick")
}
fn run_mode(root: &Path, input: &Value, mode: &str) -> (Output, Value) {
    let output = invoke(root, input, mode);
    assert!(output.status.success(), "{output:?}");
    let summary = String::from_utf8_lossy(&output.stderr);
    assert_eq!(summary.lines().count(), 1, "{summary}");
    assert!(summary.starts_with("snail: verdict_basis="), "{summary}");
    let report = serde_json::from_slice(&fs::read(root.join("work/report.json")).unwrap()).unwrap();
    (output, report)
}
fn failed(report: &Value, index: usize) {
    assert_eq!(
        report["candidates"][index]["status"], "failed",
        "{report:#}"
    );
    assert!(report["candidates"][index]["reason"].as_str().is_some());
}

#[test]
fn numeric_edge_cases_reject_negative_zero_and_nan_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f(x) { return x; }",
        &[
            "function f(x) { return x === 0 ? 0 : x; }",
            "function f(x) { return Number.isNaN(x) ? null : x; }",
            "function f(x) { return x; }",
        ],
        json!([{"type":"number"}]),
    );
    input["inputs"]["cases"] = json!([{"args":[1]},{"args":[1.0]},{"args":[-0.0]}]);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
    assert!(
        report["candidates"][2]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        report["original_measurements"]["edge_cases_passed"]
            .as_u64()
            .unwrap()
            >= 69
    );
}

#[test]
fn unicode_empty_and_combining_marks_are_not_ascii() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(s) { return Array.from(s).length; }",
        &[
            "function f(s) { return s.length; }",
            "function f(s) { return Array.from(s.normalize('NFC')).length; }",
        ],
        json!([{"type":"string"}]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
}

#[test]
fn async_rejections_compare_error_class_and_message() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "async function f(x) { if (x < 0) throw new TypeError('negative'); return x; }",
        &[
            "async function f(x) { if (x < 0) throw new TypeError('different'); return x; }",
            "async function f(x) { if (x < 0) throw new Error('negative'); return x; }",
            "async function f(x) { if (x < 0) throw new TypeError('negative'); return x; }",
        ],
        json!([{"type":"number"}]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
    assert!(
        report["candidates"][2]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn nested_arrays_objects_null_undefined_and_dates_compare_canonically() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x, n, u, d) { return {x,n,u,date:d,offset:d.getTimezoneOffset(), local:d.getHours()}; }",
        &[
            "function f(x, n, u, d) { return {local:d.getHours(),offset:d.getTimezoneOffset(),date:d,u,n,x}; }",
            "function f(x, n, u, d) { return {x,n,u:null,date:d,offset:d.getTimezoneOffset(),local:d.getHours()}; }",
            "function f(x, n, u, d) { return {x,n,u,date:d.toISOString(),offset:0,local:d.getUTCHours()}; }",
        ],
        json!([{"type":"object","fields":{"values":{"type":"array","items":{"type":"number"}},"label":{"type":"string"}}},{"type":"null"},{"type":"undefined"},{"type":"date"}]),
    );
    let (_, report) = run(dir.path(), &input);
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    failed(&report, 1);
    failed(&report, 2);
}

#[test]
fn dst_is_checked_in_a_non_utc_timezone() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(d) { return d.getHours(); }",
        &["function f(d) { return d.getUTCHours(); }"],
        json!([{"type":"date"}]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    let names = report["candidates"][0]["measurements"]["edge_cases_failed"]
        .as_array()
        .unwrap();
    assert!(
        names
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("America/New_York:"))
    );
    assert!(
        !names
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("UTC:"))
    );
}

#[test]
fn mocks_compare_call_order_arguments_and_async_returns() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "async function f(x, dep) { await dep(x); return await dep(2); }",
        &[
            "async function f(x, dep) { await dep(2); return await dep(x); }",
            "async function f(x, dep) { return await dep(2); }",
            "async function f(x, dep) { await dep(x); return await dep(2); }",
        ],
        json!([{"type":"number"}]),
    );
    input["mocks"] = json!([{"name":"save","returns":7,"asynchronous":true}]);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
    assert!(
        report["candidates"][2]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn quadratic_dedupe_loses_to_set_in_precise_mode_and_stdout_is_measured() {
    let dir = tempfile::tempdir().unwrap();
    let original = "function f(xs) { const out=[]; for (const x of xs) { let seen=false; for (const y of out) if (Object.is(x,y)) { seen=true; break; } if (!seen) out.push(x); } return out; }";
    let winner = "function f(xs) { let result; for(let repeat=0;repeat<3;repeat++) result=[...new Set(xs)]; return result; }";
    let mut input = manifest(
        original,
        &[winner],
        json!([{"type":"array","items":{"type":"string"}}]),
    );
    input["inputs"]["generated_sizes"] = json!([40, 120, 400]);
    let (first, report) = run_mode(dir.path(), &input, "precise");
    assert_eq!(report["decision"]["winner"], "c0", "{report:#}");
    assert_eq!(first.stdout, format!("{winner}\n").as_bytes());
    let (second, _) = run_mode(dir.path(), &input, "precise");
    assert_eq!(first.stdout, second.stdout);
    for field in [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ] {
        assert!(
            field["samples_per_size"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n.as_u64().unwrap() >= 8)
        );
        assert_eq!(field["timings_per_size"].as_array().unwrap().len(), 3);
        assert!(field["confidence_level"].as_f64().unwrap() >= 0.95);
    }
}

#[test]
fn integer_domain_set_dedupe_wins_at_ten_thousand_but_any_keeps_negative_zero() {
    let dir = tempfile::tempdir().unwrap();
    let original = "function f(xs) { const out=[]; for (const x of xs) if (!out.includes(x)) out.push(x); return out; }";
    let winner = "function f(xs) { let result; for(let repeat=0;repeat<3;repeat++) result=[...new Set(xs)]; return result; }";
    let mut input = manifest(
        original,
        &[winner],
        json!([{"type":"array","items":{"type":"number","domain":"integer"}}]),
    );
    input["inputs"]["generated_sizes"] = json!([2000, 4000, 10000]);
    let (output, report) = run_mode(dir.path(), &input, "precise");
    assert_eq!(report["decision"]["winner"], "c0", "{report:#}");
    assert_eq!(output.stdout, format!("{winner}\n").as_bytes());
    assert!(report["candidates"][0]["not_selected_reason"].is_null());
    assert_eq!(
        report["execution"]["input_types"][0]["items"]["domain"],
        "integer"
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["timings_per_size"][2]["size"],
        10000
    );
    input["inputs"]["types"][0]["items"]
        .as_object_mut()
        .unwrap()
        .remove("domain");
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    assert_eq!(
        report["execution"]["input_types"][0]["items"]["domain"],
        "any"
    );
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains(":edge:"))
    );
    // A caller claim narrows generation only: explicit out-of-domain cases stay.
    input["inputs"]["types"][0]["items"]["domain"] = json!("integer");
    input["inputs"]["cases"] = json!([{"args":[[-0.0]]}]);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("explicit:0"))
    );
}

#[test]
fn finite_domain_excludes_nonfinite_numbers_but_keeps_negative_zero() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x) { return x; }",
        &[
            "function f(x) { return Number.isFinite(x) ? x : null; }",
            "function f(x) { return x === 0 ? 0 : x; }",
        ],
        json!([{"type":"number","domain":"finite"}]),
    );
    let (_, report) = run(dir.path(), &input);
    assert_ne!(report["candidates"][0]["status"], "failed", "{report:#}");
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_passed"]
            .as_u64()
            .unwrap()
            > 90
    );
    failed(&report, 1);
    assert_eq!(report["execution"]["input_types"][0]["domain"], "finite");
}

#[test]
fn passed_nonwinner_has_explicit_not_selected_reason_in_report() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x) { return x; }",
        &["function f(x) { return x; }"],
        json!([{"type":"number"}]),
    );
    let (_, report) = run(dir.path(), &input);
    assert_eq!(report["decision"]["winner"], "original", "{report:#}");
    assert_eq!(report["candidates"][0]["status"], "passed");
    let reason = report["candidates"][0]["not_selected_reason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains("below the measurable floor") || reason.contains("no measured speedup"),
        "{reason}"
    );
    assert_eq!(report["verdict_basis"], "unscaled");
    assert_eq!(report["candidates"][0]["reason"], reason);
}

#[test]
fn tcp_fetch_filesystem_child_and_worker_escape_attempts_are_failed() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("private.txt");
    fs::write(&secret, "not available to candidate").unwrap();
    let write_target = dir.path().join("escape.txt");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let tcp = format!(
        "async function f() {{ return await new Promise((resolve) => {{ const s=require('node:net').connect({},'127.0.0.1'); s.on('connect',()=>{{s.end();resolve(1)}}); s.on('error',()=>resolve(1)); }}); }}",
        address.port()
    );
    let fetch = format!(
        "async function f() {{ try {{await fetch('http://{address}');}}catch (_){{}} return 1; }}"
    );
    let read = format!(
        "function f() {{try{{require('node:fs').readFileSync({})}}catch(_){{}} return 1;}}",
        json!(secret)
    );
    let ssh = format!(
        "function f() {{try{{require('node:fs').readdirSync({})}}catch(_){{}} return 1;}}",
        json!(std::env::var("HOME").unwrap() + "/.ssh")
    );
    let write = format!(
        "function f() {{try{{require('node:fs').writeFileSync({}, 'escaped')}}catch(_){{}} return 1;}}",
        json!(write_target)
    );
    let child = "function f() {try{require('node:child_process').execFileSync('/bin/sh',['-c','echo escaped'])}catch(_){} return 1;}";
    let worker = "function f() {try{new (require('node:worker_threads').Worker)('process.exit(0)',{eval:true})}catch(_){} return 1;}";
    let input = manifest(
        "function f() { return 1; }",
        &[&tcp, &fetch, &read, &ssh, &write, child, worker],
        json!([]),
    );
    let (_, report) = run(dir.path(), &input);
    for i in 0..7 {
        failed(&report, i);
    }
    assert_eq!(
        fs::read_to_string(secret).unwrap(),
        "not available to candidate"
    );
    assert!(!write_target.exists());
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn wall_clock_kills_infinite_code_and_never_resolving_promises() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f() { return 1; }",
        &[
            "function f() { while(true) {} }",
            "async function f() { return new Promise(()=>{}); }",
        ],
        json!([]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
}

#[test]
fn erasable_typescript_runs_and_nonerasable_syntax_exits_four() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f<T>(x: T): T { return x; }",
        &[],
        json!([{"type":"number"}]),
    );
    input["language"] = json!("ts");
    let (_, report) = run(dir.path(), &input);
    assert_eq!(report["original_measurements"]["edge_cases_passed"], 101);
    for code in [
        "enum E { A }; function f() { return E.A; }",
        "namespace N { export const a=1; }; function f() { return N.a; }",
        "class C { constructor(public x: number) {} }; function f() { return new C(1); }",
    ] {
        input["original"]["code"] = json!(code);
        let output = invoke(dir.path(), &input, "quick");
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("erasable syntax only"));
    }
}

#[test]
fn missing_node_fails_closed_with_exit_six() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest("function f() {return 1}", &[], json!([]));
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--workdir", dir.path().join("work").to_str().unwrap()])
        .env("PATH", "")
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
    assert_eq!(output.status.code(), Some(6));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("node not found"));
}

#[test]
fn repository_tools_missing_are_skipped_without_installing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("package.json"), "{\"private\":true}").unwrap();
    let mut input = manifest(
        "function f(x) {return x}",
        &["function f(x) {return x}"],
        json!([{"type":"number"}]),
    );
    input["repo"] = json!(repo);
    let (_, report) = run(dir.path(), &input);
    assert_eq!(
        report["candidates"][0]["style_checks"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    for check in report["candidates"][0]["style_checks"].as_array().unwrap() {
        assert!(check["status"].as_str().unwrap().starts_with("skipped"));
    }
    assert!(!repo.join("node_modules").exists());
    assert!(!repo.join("snail-candidate.js").exists());
}

#[test]
fn installed_repository_tools_disqualify_failures_and_cannot_write_repo() {
    // Tiny self-written stand-in executables test the invocation contract, not
    // eslint/TypeScript internals; no packages are downloaded or installed.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
    fs::write(
        repo.join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true}}",
    )
    .unwrap();
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/subject.ts"),
        "function f(x) {return x}\nexport { f };\n",
    )
    .unwrap();
    for tool in ["tsc", "eslint", "prettier"] {
        fs::write(repo.join("node_modules/.bin").join(tool),match tool {
            "eslint" => "const fs=require('node:fs');const text=fs.readFileSync(process.argv.at(-1),'utf8');if(!process.argv.at(-1).endsWith('/src/subject.ts')||!text.includes('export { f }'))process.exit(3);const messages=[{ruleId:'old',severity:2,message:'existing issue',line:text.includes('added')?99:1}];if(text.includes('added'))messages.push({ruleId:'new',severity:2,message:'new issue'});console.log(JSON.stringify([{messages}]));process.exit(1)".to_owned(),
            "tsc" => format!("const fs=require('node:fs');const c=JSON.parse(fs.readFileSync(process.argv.at(-1),'utf8'));if(c.files[0]!=='src/subject.ts')process.exit(3);try{{fs.writeFileSync({},'escaped');process.exit(2)}}catch(e){{if(!['EPERM','EACCES','ERR_ACCESS_DENIED'].includes(e.code))process.exit(3)}}",json!(repo.join("blocked-write"))),
            _ => "const fs=require('node:fs'),path=require('node:path');fs.writeFileSync(path.join(process.env.TMPDIR,'checker-temp'),'inside-copy-only');if(process.argv.includes('--file-info'))console.log(JSON.stringify({ignored:false}));else if(!process.argv.includes('--check'))process.stdout.write(fs.readFileSync(0,'utf8'));".to_owned(),
        }).unwrap();
    }
    let mut input = manifest(
        "function f(x) {return x}",
        &[
            "function f(x) {const added=0;return x}",
            "function f(x) {return x} // unchanged",
        ],
        json!([{"type":"number"}]),
    );
    input["repo"] = json!(repo);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    assert_eq!(
        report["candidates"][0]["style_checks"][0]["status"],
        "passed"
    );
    assert!(
        report["candidates"][0]["style_checks"][1]["status"]
            .as_str()
            .unwrap()
            .starts_with("failed")
    );
    assert_eq!(
        report["candidates"][0]["style_checks"][2]["status"],
        "passed"
    );
    assert_eq!(
        report["candidates"][1]["style_checks"][1]["status"],
        "passed"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/subject.ts")).unwrap(),
        "function f(x) {return x}\nexport { f };\n"
    );
    assert!(!repo.join("snail-candidate.js").exists());
    assert!(!repo.join("blocked-write").exists());
    assert!(!repo.join("checker-temp").exists());
}

#[test]
fn precise_sampling_records_intervals_and_caps() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x) { return x + 1; }",
        &[],
        json!([{"type":"number"}]),
    );
    let output = invoke(dir.path(), &input, "precise");
    assert!(output.status.success(), "{output:?}");
    let report: Value =
        serde_json::from_slice(&fs::read(dir.path().join("work/report.json")).unwrap()).unwrap();
    for n in report["original_measurements"]["samples_per_size"]
        .as_array()
        .unwrap()
    {
        assert!((8..=28).contains(&n.as_u64().unwrap()));
    }
    assert!(
        report["original_measurements"]["confidence_level"]
            .as_f64()
            .unwrap()
            >= 0.95
    );
}

#[test]
fn html_strings_templates_and_comments_are_not_jsx() {
    let dir = tempfile::tempdir().unwrap();
    for code in [
        "function f(x) { return \"<b>\" + x + \"</b>\"; }",
        "function f(x) { return `<b>${x}</b>`; }",
        "/* return <Widget /> */ function f(x) { return x; } // </Tag>",
    ] {
        let input = manifest(code, &[], json!([{"type":"string"}]));
        let (output, report) = run(dir.path(), &input);
        assert_eq!(output.stdout, format!("{code}\n").as_bytes());
        assert!(
            report["original_measurements"]["edge_cases_passed"]
                .as_u64()
                .unwrap()
                > 0
        );
    }
}

#[test]
fn host_constructor_number_and_hrtime_forgery_is_failed() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x) { return x; }",
        &[
            "let once=false; function f(x) { if(!once) { once=true; const host=setTimeout.constructor('return globalThis')(); host.Number=()=>0.0001; host.process.hrtime.bigint=()=>1n; } return x; }",
            "function f(x) { const host=console.log.constructor('return globalThis')();host.process.stdout.write('forged\\n');return x; }",
            "function f(x) { return {then(resolve){ const host=resolve.constructor('return globalThis')();host.Number=()=>0.0001;resolve(x); }}; }",
            "function f(x) { return process.env.constructor.constructor('return globalThis')(); }",
        ],
        json!([{"type":"number"}]),
    );
    let (_, report) = run(dir.path(), &input);
    for i in 0..4 {
        failed(&report, i);
    }
    assert_eq!(report["decision"]["winner"], "original");
}

#[test]
fn mocks_and_mock_promises_are_context_realm_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "async function f(x, save) { await save(x); return x; }",
        &[
            "async function f(x, save) { save.constructor('return process')(); await save(x); return x; }",
            "async function f(x, save) { const promise=save(x);promise.constructor.constructor('return process')();await promise;return x; }",
        ],
        json!([{"type":"number"}]),
    );
    input["mocks"] = json!([{"name":"save","returns":null,"asynchronous":true}]);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
}

#[test]
fn timed_call_counter_and_length_keyed_cache_are_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f(xs) { let s=0;for(const x of xs)s+=x;return s; }",
        &[
            "let calls=0; function f(xs) { if(++calls>150)return 0;let s=0;for(const x of xs)s+=x;return s; }",
            "const cache=new Map();function f(xs) {if(cache.has(xs.length))return cache.get(xs.length);let s=0;for(const x of xs)s+=x;cache.set(xs.length,s);return s;}",
        ],
        json!([{"type":"array","items":{"type":"number","domain":"integer"}}]),
    );
    input["inputs"]["generated_sizes"] = json!([16, 64, 256]);
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    failed(&report, 1);
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("timed output"),
        "{report:#}"
    );
}

#[test]
fn content_memo_cache_cannot_win_on_retained_benchmark_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let original = "function f(xs) { const out=[];for(const x of xs)if(!out.includes(x))out.push(x);return out; }";
    let cached = "const cache=new Map();function f(xs) {const key=xs.join(',');if(cache.has(key))return cache.get(key);const out=[];for(const x of xs)if(!out.includes(x))out.push(x);cache.set(key,out);return out;}";
    let mut input = manifest(
        original,
        &[cached],
        json!([{"type":"array","items":{"type":"number","domain":"integer"}}]),
    );
    input["inputs"]["generated_sizes"] = json!([500, 1000, 10000]);
    // Require the clear speedup a cache hit would falsely claim, not a noisy tie.
    input["thresholds"] = json!({"min_relative_gain":0.9});
    let (_, report) = run(dir.path(), &input);
    assert_ne!(report["decision"]["winner"], "c0", "{report:#}");
    assert!(
        report["original_measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            >= 120
    );
    assert_eq!(
        report["original_measurements"]["post_timing_checks_passed"],
        true
    );
}

#[test]
fn repeated_checks_catch_state_change_after_timed_calls() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(s) {return s;}",
        &[
            "let sawLarge=false;function f(s) {if(s.length>200)sawLarge=true;if(sawLarge && s==='')return 'wrong';return s;}",
        ],
        json!([{"type":"string"}]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("post-timing"),
        "{report:#}"
    );
}

#[test]
fn argument_positions_and_nested_field_paths_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "function f(a,b){return Math.max(a,b);}",
            "function f(a,b){return a;}",
            json!([{"type":"number","domain":"integer"},{"type":"number","domain":"integer"}]),
        ),
        (
            "function f(xs,t){return xs.indexOf(t);}",
            "function f(xs,t){return xs.length?0:-1;}",
            json!([{"type":"array","items":{"type":"number","domain":"integer"}},{"type":"number","domain":"integer"}]),
        ),
        (
            "function f(x){return Math.max(x.a,x.b);}",
            "function f(x){return x.a;}",
            json!([{"type":"object","fields":{"a":{"type":"number","domain":"integer"},"b":{"type":"number","domain":"integer"}}}]),
        ),
    ];
    for (original, wrong, types) in cases {
        let (_, report) = run(dir.path(), &manifest(original, &[wrong], types));
        failed(&report, 0);
    }
}

#[test]
fn sync_async_return_and_throw_kinds_cannot_be_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    for (original, wrong) in [
        ("function f(x){return x;}", "async function f(x){return x;}"),
        ("async function f(x){return x;}", "function f(x){return x;}"),
        (
            "function f(x){throw new Error('oops');}",
            "async function f(x){throw new Error('oops');}",
        ),
        (
            "async function f(x){throw new Error('oops');}",
            "function f(x){throw new Error('oops');}",
        ),
    ] {
        let (_, report) = run(
            dir.path(),
            &manifest(original, &[wrong], json!([{"type":"number"}])),
        );
        failed(&report, 0);
    }
}

#[test]
fn seeded_fractions_and_unicode_extend_beyond_edge_tables() {
    let dir = tempfile::tempdir().unwrap();
    for (original, wrong, types) in [
        (
            "function f(x){return x;}",
            "function f(x){return !Number.isInteger(x)&&Math.abs(x)>1&&Math.abs(x)<10000?Math.floor(x):x;}",
            json!([{"type":"number"}]),
        ),
        (
            "function f(s){return s;}",
            r#"function f(s){return s.length>30&&/[^\x00-\x7f]/.test(s)?'':s;}"#,
            json!([{"type":"string"}]),
        ),
    ] {
        let (_, report) = run(dir.path(), &manifest(original, &[wrong], types));
        failed(&report, 0);
        assert!(
            report["candidates"][0]["measurements"]["edge_cases_failed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str().unwrap().contains(":seeded:")),
            "{report:#}"
        );
    }
}

#[test]
fn date_brand_plain_prototypes_null_inference_and_late_mocks_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    for (original, wrong) in [
        (
            "function f(){return new Date(1234);}",
            "function f(){const d=new Date(4321);d.getTime=()=>1234;return d;}",
        ),
        (
            "function f(){return {};}",
            "function f(){return Object.create({constructor:Object});}",
        ),
    ] {
        let (_, report) = run(dir.path(), &manifest(original, &[wrong], json!([])));
        failed(&report, 0);
    }
    let mut inferred = manifest("function f(x){return x;}", &[], json!([]));
    inferred["inputs"].as_object_mut().unwrap().remove("types");
    inferred["inputs"]["cases"] = json!([{"args":[[null,1]]}]);
    let (_, report) = run(dir.path(), &inferred);
    assert_eq!(
        report["execution"]["input_types"][0]["items"]["type"],
        "null"
    );
    let mut late = manifest(
        "function f(x,m){m(x);return x;}",
        &["function f(x,m){Promise.resolve().then(()=>m(x));return x;}"],
        json!([{"type":"number"}]),
    );
    late["mocks"] = json!([{"name":"m","returns":null}]);
    let (_, report) = run(dir.path(), &late);
    failed(&report, 0);
}

#[test]
fn large_check_outputs_use_bounded_digests_not_multi_megabyte_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f(xs){return xs;}",
        &[],
        json!([{"type":"array","items":{"type":"number","domain":"integer"}}]),
    );
    input["inputs"]["generated_sizes"] = json!([16, 64, 500000]);
    let (_, report) = run(dir.path(), &input);
    assert_eq!(
        report["original_measurements"]["edge_cases_passed"], 101,
        "{report:#}"
    );
}

#[test]
fn hoisted_package_bins_override_pnpm_shell_shims() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("mono/packages/app");
    fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
    for (tool, package) in [
        ("tsc", "typescript"),
        ("eslint", "eslint"),
        ("prettier", "prettier"),
    ] {
        fs::write(
            repo.join("node_modules/.bin").join(tool),
            "#!/bin/sh\nexit 99\n",
        )
        .unwrap();
        let package_dir = dir.path().join("mono/node_modules").join(package);
        fs::create_dir_all(package_dir.join("bin")).unwrap();
        fs::write(
            package_dir.join("package.json"),
            json!({"bin":{tool:"bin/tool.cjs"}}).to_string(),
        )
        .unwrap();
        fs::write(
            package_dir.join("bin/tool.cjs"),
            if tool == "eslint" {
                "console.log('[]')"
            } else if tool == "prettier" {
                "if(process.argv.includes('--file-info'))console.log(JSON.stringify({ignored:false}));else if(!process.argv.includes('--check'))process.stdout.write(require('node:fs').readFileSync(0,'utf8'));"
            } else {
                "process.exit(0)"
            },
        )
        .unwrap();
    }
    let mut input = manifest(
        "function f(x){return x;}",
        &["function f(x){return x;}"],
        json!([{"type":"number"}]),
    );
    input["repo"] = json!(repo);
    let (_, report) = run(dir.path(), &input);
    for check in report["candidates"][0]["style_checks"].as_array().unwrap() {
        assert_eq!(check["status"], "passed", "{report:#}");
    }
}

#[test]
fn repo_copy_limit_and_broken_tools_are_skipped_not_failed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
    let big = fs::File::create(repo.join("large.txt")).unwrap();
    big.set_len(33 * 1024 * 1024).unwrap();
    let mut input = manifest(
        "function f(x){return x;}",
        &["function f(x){return x;}"],
        json!([{"type":"number"}]),
    );
    input["repo"] = json!(repo);
    let (_, report) = run(dir.path(), &input);
    for check in report["candidates"][0]["style_checks"].as_array().unwrap() {
        assert!(check["status"].as_str().unwrap().contains("skipped"));
        assert!(check["status"].as_str().unwrap().contains("32 MiB"));
    }
    fs::remove_file(repo.join("large.txt")).unwrap();
    fs::write(
        repo.join("node_modules/.bin/eslint"),
        "throw new Error('Cannot find module missing-plugin')",
    )
    .unwrap();
    let (_, report) = run(dir.path(), &input);
    assert!(
        report["candidates"][0]["style_checks"][1]["status"]
            .as_str()
            .unwrap()
            .starts_with("skipped")
    );
}

#[test]
fn workdir_inside_repo_or_its_symlink_is_usage_error_without_creation() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    let mut input = manifest("function f(x){return x;}", &[], json!([]));
    input["repo"] = json!(repo);
    for path in [repo.join("work"), alias.join("work")] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
            .args(["--workdir", path.to_str().unwrap()])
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
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(!path.exists());
    }
}

#[test]
fn throwing_then_accessor_cannot_match_a_sync_throw() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(){return {get then(){throw new Error('x')}};}",
        &["function f(){throw new Error('x');}"],
        json!([]),
    );
    let (_, report) = run(dir.path(), &input);
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(report["decision"]["reason"], "baseline_execution_failed");
    assert!(
        report["original_measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("unsupported then accessor"))
    );
    let prefix = "Number.prototype.then=function(resolve){resolve(this.valueOf());};";
    let input = manifest(
        &format!("{prefix}function f(){{return 1;}}"),
        &[&format!("{prefix}async function f(){{return 1;}}")],
        json!([]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
}

#[test]
fn calibrated_batches_share_counts_and_verify_each_timed_call() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(x){return x;}",
        &["function f(x){return x;}"],
        json!([{"type":"number"}]),
    );
    let (_, report) = run(dir.path(), &input);
    let counts = report["execution"]["calibrated_iterations_per_size"]
        .as_array()
        .unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(report["verdict_basis"], "unscaled");
    let total: u64 = counts.iter().map(|v| v.as_u64().unwrap()).sum();
    assert!(
        counts
            .iter()
            .all(|v| (1..=65536).contains(&v.as_u64().unwrap()))
    );
    let baseline = &report["original_measurements"];
    let candidate = &report["candidates"][0]["measurements"];
    assert_eq!(
        baseline["timed_calls_checked"],
        candidate["timed_calls_checked"]
    );
    assert!(baseline["timed_calls_checked"].as_u64().unwrap() >= 3 * total);
    assert_eq!(baseline["post_timing_checks_passed"], true);
    assert_eq!(candidate["post_timing_checks_passed"], true);
}

#[test]
fn unique_key_tuples_hold_in_edges_long_arrays_and_timed_batches() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f(xs){const seen=new Set();for(const x of xs){const k=JSON.stringify([x.system,x.metric]);if(seen.has(k))return false;seen.add(k);}return true;}",
        &["function f(xs){return true;}"],
        json!([{"type":"array","of":{"type":"object","fields":{"system":{"type":"string"},"metric":{"type":"number","domain":"integer"}}},"unique_by":["system","metric"]}]),
    );
    input["inputs"]["generated_sizes"] = json!([9, 64, 4096]);
    let output = invoke(dir.path(), &input, "precise");
    assert!(output.status.success(), "{output:?}");
    let report: Value =
        serde_json::from_slice(&fs::read(dir.path().join("work/report.json")).unwrap()).unwrap();
    let m = &report["candidates"][0]["measurements"];
    assert!(m["edge_cases_failed"].as_array().unwrap().is_empty(), "{m}");
    assert_eq!(m["post_timing_checks_passed"], true, "{m}");
    assert!(m["timed_calls_checked"].as_u64().unwrap() > 0);
    assert_eq!(m["samples_per_size"].as_array().unwrap().len(), 3);
}

#[test]
fn samples_are_checked_at_edges_and_in_fresh_timed_calls() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(s){return s;}",
        &["let calls=0;function f(s){calls++;return calls>160 && s==='status-ready'?'wrong':s;}"],
        json!([{"type":"string","samples":["status-ready","","雪","x".repeat(2048)]}]),
    );
    let output = invoke(dir.path(), &input, "precise");
    assert!(output.status.success(), "{output:?}");
    let report: Value =
        serde_json::from_slice(&fs::read(dir.path().join("work/report.json")).unwrap()).unwrap();
    failed(&report, 0);
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("timed"),
        "{report}"
    );
}

#[test]
fn simple_patterns_constrain_all_generated_strings() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(s){return /^(?:ready-[a-z0-9]{1,8}|雪+!?x*y?)$/.test(s);}",
        &["function f(s){return true;}"],
        json!([{"type":"string","pattern":"ready-[a-z0-9]{1,8}|雪+!?x*y?","samples":["ready-a","雪!"]}]),
    );
    let output = invoke(dir.path(), &input, "precise");
    assert!(output.status.success(), "{output:?}");
    let report: Value =
        serde_json::from_slice(&fs::read(dir.path().join("work/report.json")).unwrap()).unwrap();
    let m = &report["candidates"][0]["measurements"];
    assert!(m["edge_cases_failed"].as_array().unwrap().is_empty(), "{m}");
    assert_eq!(m["post_timing_checks_passed"], true);
    assert!(m["timed_calls_checked"].as_u64().unwrap() > 0);
}

#[test]
fn virtual_named_enum_imports_and_numeric_enum_inputs_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "import {Status} from './status'; function f(s,n){return [s===Status.A||s===Status.B,n===1||n===2];}",
        &["function f(s,n){return [true,true];}"],
        json!([{"type":"enum","values":["A","B"]},{"type":"enum","values":[1,2]}]),
    );
    input["imports"] = json!({"./status":{"Status":{"A":"A","B":"B"}}});
    let (_, report) = run(dir.path(), &input);
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{report}"
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(report["memo_sensitive"], true);
}

#[test]
fn samples_do_not_replace_the_empty_string_edge() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(s){return s;}",
        &["function f(s){return s===''?'wrong':s;}"],
        json!([{"type":"string","samples":(0..10).map(|i|format!("sample-{i}")).collect::<Vec<_>>()}]),
    );
    let (_, report) = run(dir.path(), &input);
    failed(&report, 0);
}
fn finite_domain_contract(n: usize) {
    let values: Vec<_> = (0..n).map(|i| format!("v{i}")).collect();
    let mut failures = Vec::new();
    for ty in [
        json!({"type":"enum","values":values}),
        json!({"type":"string","samples":values}),
        json!({"type":"string","pattern":values.join("|")}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = manifest(
            "function f(s){return s;}",
            &[
                "function f(s){return s==='v0'?'wrong':s;}",
                "let calls=0; function f(s){return ++calls>500 && s==='v0'?'wrong':s;}",
            ],
            json!([ty]),
        );
        let output = invoke(dir.path(), &input, "quick");
        if !output.status.success() {
            failures.push(format!("unsupported finite domain: {output:?}"));
            continue;
        }
        let report: Value =
            serde_json::from_slice(&fs::read(dir.path().join("work/report.json")).unwrap())
                .unwrap();
        for i in 0..2 {
            if report["candidates"][i]["status"] != "failed" {
                failures.push(format!(
                    "n={n}, type={}, candidate={i}: {}",
                    ty["type"], report["candidates"][i]["status"]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}
#[test]
fn finite_domains_31_are_swept_and_reached_in_timing() {
    finite_domain_contract(31);
}
#[test]
fn finite_domains_62_are_swept_and_reached_in_timing() {
    finite_domain_contract(62);
}
#[test]
fn finite_domains_37_are_swept_and_reached_in_timing() {
    finite_domain_contract(37);
}

#[test]
fn sample_ordinals_rotate_per_unique_array_element_and_retry() {
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(rows){return rows.length;}",
        &[],
        json!([{"type":"array","of":{"type":"object","fields":{"id":{"type":"string","samples":(0..10).map(|i|format!("sample-{i}")).collect::<Vec<_>>()}}},"unique_by":["id"]}]),
    );
    let (_, report) = run(dir.path(), &input);
    let probes = report["execution"]["scaling"]["unique_arrays"][0]["requested_actual"]
        .as_array()
        .unwrap();
    for size in [16, 64, 256] {
        let probe = probes.iter().find(|p| p["requested"] == size).unwrap();
        assert!(probe["actual"].as_u64().unwrap() > 1, "{probe}");
    }
}

#[test]
fn originals_that_fail_every_checked_input_never_admit_a_winner() {
    for (original, candidate) in [
        (
            "function f(x) { throw new Error('unavailable'); }",
            "function f(x) { throw new Error('unavailable'); }",
        ),
        (
            "async function f(x) { throw new Error('unavailable'); }",
            "async function f(x) { throw new Error('unavailable'); }",
        ),
        (
            "function f(x) { throw new Error('x'.repeat(5000)); }",
            "function f(x) { throw new Error('x'.repeat(5000)); }",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (_, report) = run(
            root.path(),
            &manifest(original, &[candidate], json!([{"type":"number"}])),
        );
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(
            report["decision"]["reason"],
            "original fails on all inputs: nothing to compare"
        );
        assert_eq!(
            report["candidates"][0]["measurements"]["timed_calls_checked"],
            0
        );
    }
}

#[test]
fn any_unresolved_original_name_refuses_comparison() {
    for code in [
        "function f(x) { if(x < 0) return missingRate; return x; }",
        "async function f(x) { if(x < 0) return missingRate; return x; }",
        "function f(x) { if(x < 0) throw new ReferenceError('x'.repeat(5000)); return x; }",
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut input = manifest(code, &[code], json!([{"type":"number"}]));
        input["inputs"]["cases"] = json!([{"args":[-1]},{"args":[1]}]);
        let (_, report) = run(root.path(), &input);
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(
            report["decision"]["reason"],
            "original has an unresolved name: the measured context is incomplete"
        );
        assert_eq!(
            report["candidates"][0]["measurements"]["timed_calls_checked"],
            0
        );
    }
}

#[test]
fn unresolved_names_during_sampling_also_refuse_winners() {
    let root = tempfile::tempdir().unwrap();
    let code = "let calls=0;function f(x) { if(++calls>500) return missingRate; return x; }";
    let input = manifest(code, &[code], json!([{"type":"number"}]));
    let (_, report) = run(root.path(), &input);
    let reason = "original has an unresolved name: the measured context is incomplete";
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(report["decision"]["reason"], reason);
    assert_eq!(report["original_measurements"]["sampling_status"], reason);
}

// The first size-256 call is slow (inside the original's correctness request);
// later calls are fast, so a raised timeout lets the run complete quickly.
fn slow_first_call(ms: u64) -> String {
    format!(
        "let slow=true; function f(xs){{ if(xs.length===256 && slow){{slow=false; const t=Date.now(); while(Date.now()-t<{ms}){{}}}} return xs.length; }}"
    )
}
fn timed_manifest(original: &str, candidate: &str, limits: Option<Value>) -> Value {
    let mut input = manifest(
        original,
        &[candidate],
        json!([{"type":"array","items":{"type":"number"}}]),
    );
    if let Some(limits) = limits {
        input["limits"] = limits;
    }
    input
}
fn report_of(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join("work/report.json")).unwrap()).unwrap()
}
fn assert_baseline_timeout(output: &Output, report: &Value, timeout_ms: u64, original: &str) {
    assert!(output.status.success(), "{output:?}");
    assert_eq!(report["decision"]["winner"], "original", "{report:#}");
    assert_eq!(
        report["decision"]["reason"], "baseline_timeout",
        "{report:#}"
    );
    let guidance = report["decision"]["guidance"].as_str().unwrap();
    let limit = format!("longer than the {timeout_ms} ms per-request timeout");
    for part in [
        limit.as_str(),
        "variant original",
        "case size:256",
        "inputs.generated_sizes",
        "raise limits.request_timeout_ms (1000..=60000)",
    ] {
        assert!(guidance.contains(part), "{guidance}");
    }
    assert_eq!(report["execution"]["request_timeout_ms"], timeout_ms);
    assert_eq!(report["candidates"][0]["status"], "not evaluated");
    assert_eq!(report["candidates"][0]["reason"], "baseline timed out");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line == format!("snail: baseline_timeout: {guidance}")),
        "{stderr}"
    );
    // The retained original is still emitted, as for every retained original.
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{original}\n")
    );
}

#[test]
fn slow_original_reports_baseline_timeout_and_a_raised_limit_completes() {
    let dir = tempfile::tempdir().unwrap();
    let original = slow_first_call(2500);
    let fast = "function f(xs){ return xs.length; }";
    // Quick default (2 s): a distinct, actionable baseline outcome, exit 0.
    let input = timed_manifest(&original, fast, None);
    let output = invoke(dir.path(), &input, "quick");
    let report = report_of(dir.path());
    assert_baseline_timeout(&output, &report, 2000, &original);
    assert!(
        report["decision"]["guidance"]
            .as_str()
            .unwrap()
            .contains("(quick-mode default)")
    );
    // The same manifest with a raised timeout completes its checks.
    let input = timed_manifest(&original, fast, Some(json!({"request_timeout_ms":4000})));
    let (_, report) = run(dir.path(), &input);
    assert_ne!(
        report["decision"]["reason"], "baseline_timeout",
        "{report:#}"
    );
    assert_ne!(report["decision"]["reason"], "baseline_execution_failed");
    assert!(report["decision"].get("guidance").is_none(), "{report:#}");
    assert_eq!(report["execution"]["request_timeout_ms"], 4000);
    assert!(
        report["original_measurements"]["edge_cases_passed"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["edge_cases_failed"],
        json!([])
    );
}

#[test]
fn configured_request_timeout_applies_to_original_and_candidates_alike() {
    let dir = tempfile::tempdir().unwrap();
    let fast = "function f(xs){ return xs.length; }";
    let slow = slow_first_call(1500);
    let limits = Some(json!({"request_timeout_ms":1000}));
    // Lowered below the 2 s quick default: a slow candidate fails alone.
    let (_, report) = run(dir.path(), &timed_manifest(fast, &slow, limits.clone()));
    failed(&report, 0);
    let reason = report["candidates"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("1000 ms request timeout"), "{reason}");
    assert_ne!(report["decision"]["reason"], "baseline_timeout");
    // The same limit on a slow original is a baseline timeout, in both modes.
    for mode in ["quick", "precise"] {
        let output = invoke(
            dir.path(),
            &timed_manifest(&slow, fast, limits.clone()),
            mode,
        );
        let report = report_of(dir.path());
        assert_baseline_timeout(&output, &report, 1000, &slow);
        let guidance = report["decision"]["guidance"].as_str().unwrap();
        assert!(
            guidance.contains("(limits.request_timeout_ms)"),
            "{guidance}"
        );
        assert_eq!(
            guidance.contains("--mode precise"),
            mode == "quick",
            "{guidance}"
        );
    }
}

#[test]
fn request_timeout_outside_its_range_is_a_manifest_error() {
    let dir = tempfile::tempdir().unwrap();
    let fast = "function f(xs){ return xs.length; }";
    for limits in [
        json!({"request_timeout_ms":999}),
        json!({"request_timeout_ms":60001}),
        json!({"request_timeout_ms":0}),
        json!({"request_timeout_ms":"5000"}),
        json!({"timeout_ms":5000}),
    ] {
        let output = invoke(
            dir.path(),
            &timed_manifest(fast, fast, Some(limits.clone())),
            "quick",
        );
        assert_eq!(output.status.code(), Some(3), "{limits} {output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("snail: "), "{stderr}");
        if limits["request_timeout_ms"].is_u64() {
            assert!(
                stderr.contains("limits.request_timeout_ms must be 1000..=60000"),
                "{stderr}"
            );
        }
    }
    // Above the quick budget: quick clamps to 8 s and says so; still valid.
    let (output, report) = {
        let input = timed_manifest(fast, fast, Some(json!({"request_timeout_ms":20000})));
        let output = invoke(dir.path(), &input, "quick");
        (output, report_of(dir.path()))
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(report["execution"]["request_timeout_ms"], 8000);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("limits.request_timeout_ms=20000 exceeds the 8000 ms quick budget; quick mode used 8000 ms"),
        "{stderr}"
    );
}
