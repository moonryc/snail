//! Public, self-written fixture only. One real-server suite reuses one 100k-row
//! template; snail clones it for every CLI invocation. Never uses a host DB.
use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use postgres::{Client, NoTls};
use serde_json::{Value, json};

fn manifest(template: &str, original: &str, candidates: &[(&str, &str)]) -> Value {
    json!({"version":1,"language":"sql","original":{"code":original},
        "candidates":candidates.iter().map(|(id,code)|json!({"id":id,"code":code,"source":"agent"})).collect::<Vec<_>>(),
        "inputs":{"cases":[{"args":[0]},{"args":[12]}],"seed":42},
        "postgres":{"template":template,"parameters":[{"type":"int"}],
            "scales":[{"size":10,"args":[10],"jitter":[2]}, {"size":30,"args":[30],"jitter":[2]}, {"size":60,"args":[60],"jitter":[2]}]}})
}
fn run(url: &str, m: &Value) -> (Output, Option<Value>, f64) {
    run_mode(url, m, "quick")
}
fn run_mode(url: &str, m: &Value, mode: &str) -> (Output, Option<Value>, f64) {
    let start = Instant::now();
    let work = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            work.path().to_str().unwrap(),
            "--mode",
            mode,
            "--pg-url",
            url,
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
        .write_all(m.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let report = std::fs::read(work.path().join("report.json"))
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap());
    (output, report, start.elapsed().as_secs_f64())
}
fn success(url: &str, m: &Value) -> Value {
    success_mode(url, m, "quick")
}
fn success_mode(url: &str, m: &Value, mode: &str) -> Value {
    eprintln!("scenario: {}", m["original"]["code"].as_str().unwrap());
    let (out, report, wall) = run_mode(url, m, mode);
    assert!(out.status.success(), "{out:?}");
    // Keep the existing quick fixture bound; positive selection is a separate
    // precise contract, not an assertion about an exploratory partial budget.
    if mode == "quick" {
        assert!(wall < 10., "quick took {wall}s");
    }
    eprintln!("evaluation wall {wall:.3}s");
    let report = report.unwrap();
    assert_eq!(report["postgres"]["scratch_cleaned"], true);
    for candidate in report["candidates"].as_array().unwrap() {
        if candidate["status"] != "winner" {
            assert!(candidate["not_selected_reason"].is_string(), "{report}");
        }
    }
    report
}
fn completed_winner(url: &str, m: &Value, id: &str) -> Value {
    let report = success_mode(url, m, "precise");
    assert_eq!(report["quick_budget_reached"], false, "{report}");
    assert!(report["pre_run_estimate"].is_object(), "{report}");
    assert_eq!(report["decision"]["winner"], id, "{report}");
    let candidate = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap();
    for measurements in [&report["original_measurements"], &candidate["measurements"]] {
        assert_eq!(measurements["post_timing_checks_passed"], true, "{report}");
        let samples = measurements["samples_per_size"].as_array().unwrap();
        assert_eq!(samples.len(), 3, "{report}");
        assert!(samples.iter().all(|n| n.as_u64().unwrap() >= 3), "{report}");
        assert_eq!(
            measurements["timings_per_size"].as_array().unwrap().len(),
            3,
            "{report}"
        );
    }
    report
}
fn checks_passed(report: &Value) {
    let c = &report["candidates"][0];
    assert!(
        matches!(c["status"].as_str(), Some("passed" | "winner")),
        "{report:#}"
    );
    assert_eq!(c["measurements"]["post_timing_checks_passed"], true);
    assert_eq!(c["measurements"]["edge_cases_failed"], json!([]));
    assert!(c["measurements"]["edge_cases_passed"].as_u64().unwrap() > 0);
    assert!(c["measurements"]["timed_calls_checked"].as_u64().unwrap() > 0);
}
fn error(url: &str, m: &Value, code: i32, fragment: &str) {
    let (out, report, _) = run(url, m);
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(report.is_none());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(fragment),
        "{out:?}"
    );
}
struct Template {
    url: String,
    name: String,
}
impl Drop for Template {
    fn drop(&mut self) {
        Client::connect(&self.url, NoTls)
            .unwrap()
            .batch_execute(&format!("DROP DATABASE IF EXISTS {}", self.name))
            .unwrap();
    }
}
fn refresh(url: &str, name: &str, sql: &str) -> Output {
    let work = tempfile::tempdir().unwrap();
    let dump = work.path().join("fixture.sql");
    std::fs::write(&dump, sql).unwrap();
    Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            work.path().to_str().unwrap(),
            "--pg-url",
            url,
            "pg-template",
            "--template",
            name,
            "--from",
            dump.to_str().unwrap(),
        ])
        .output()
        .unwrap()
}
fn assert_no_scratch(admin: &mut Client) {
    let n: i64 = admin
        .query_one(
            "SELECT count(*) FROM pg_database WHERE datname LIKE 'snail_run_%'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 0, "scratch database leaked");
}

#[test]
fn real_postgres_contract() {
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!(
            "SKIP PostgreSQL real-server suite: set SNAIL_TEST_PG_URL to a disposable server (CI runs it)"
        );
        return;
    };
    eprintln!("PostgreSQL tests: caller-supplied disposable server; TZ=UTC; URL redacted");
    let start = Instant::now();
    let mut admin = Client::connect(&url, NoTls).unwrap();
    let template = Template {
        url: url.clone(),
        name: format!("snail_tpl_tests_{}", std::process::id()),
    };
    let setup = Instant::now();
    let out = refresh(&url, &template.name, include_str!("fixtures/postgres.sql"));
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
    eprintln!("fixture setup {:.3}s", setup.elapsed().as_secs_f64());
    let template_config = || {
        let mut c: postgres::Config = url.parse().unwrap();
        c.dbname(&template.name);
        c
    };
    // Remove no outside resources; every connection below names our own template.
    let mut tpl = template_config().connect(NoTls).unwrap();
    assert_eq!(
        tpl.query_one("SELECT count(*) FROM orders", &[])
            .unwrap()
            .get::<_, i64>(0),
        100000
    );
    drop(tpl);

    // Correlated N+1 scans vs a single aggregate + JOIN. Largest input sees 60+
    // customers before the explicit workload cap. Both have identical columns,
    // NULLs and duplicate semantics.
    let original = "SELECT c.id, (SELECT sum(o.amount) FROM orders o WHERE o.customer_id=c.id) AS total FROM customers c WHERE c.id <= greatest(0,least($1,30))";
    let joined = "SELECT c.id, s.total FROM customers c LEFT JOIN (SELECT customer_id,sum(amount) AS total FROM orders GROUP BY customer_id) s ON s.customer_id=c.id WHERE c.id <= greatest(0,least($1,30))";
    // greatest/least are safe built-ins explicitly included in the subset.
    let m = manifest(&template.name, original, &[("join", joined)]);
    let report = completed_winner(&url, &m, "join");
    assert_eq!(report["decision"]["winner"], "join", "{report}");
    assert!(
        report["original_measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            > 3
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert!(
        !report["postgres"]["explain_original"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !report["postgres"]["explain_winner"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // OFFSET -> keyset over contiguous public IDs, with a safe clamp for edges.
    let offset = "SELECT id FROM orders ORDER BY id OFFSET greatest(0,least($1,99000)) LIMIT 10";
    let keyset = "SELECT id FROM orders WHERE id>greatest(0,least($1,99000)) ORDER BY id LIMIT 10";
    let mut m = manifest(&template.name, offset, &[("keyset", keyset)]);
    for (s, n) in m["postgres"]["scales"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip([30000, 60000, 90000])
    {
        s["args"] = json!([n]);
    }
    let report = completed_winner(&url, &m, "keyset");
    assert_eq!(report["decision"]["winner"], "keyset", "{report}");
    assert_eq!(report["postgres"]["ordered"], true);

    // IN's array-expanded list vs ANY, with NULLs/duplicates and every array
    // length. A fixed five-slot list is NOT equivalent; test it as a loser.
    let mut m = manifest(
        &template.name,
        "SELECT id FROM orders WHERE id IN (SELECT unnest($1)) AND id >= $2",
        &[(
            "any",
            "SELECT id FROM orders WHERE id = ANY($1) AND id >= $2",
        )],
    );
    m["postgres"]["parameters"] =
        json!([{"type":"array","items":{"type":"nullable","items":{"type":"int"}}},{"type":"int"}]);
    m["inputs"]["cases"] = json!([{"args":[[1,null,2,2],0]},{"args":[[],1]}]);
    for s in m["postgres"]["scales"].as_array_mut().unwrap() {
        s["args"] = json!([[1, 2, 2, null, 1000], 0]);
        s["jitter"] = json!([0, 2]);
    }
    m["candidates"].as_array_mut().unwrap().push(json!({"id":"fixed_prefix","code":"SELECT id FROM orders WHERE id IN ($1[1],$1[2],$1[3],$1[4],$1[5]) AND id >= $2","source":"agent"}));
    let report = success(&url, &m);
    assert_ne!(report["candidates"][0]["status"], "failed", "{report}");
    assert_eq!(
        report["candidates"][1]["status"], "failed",
        "fixed prefix must lose on longer generated arrays: {report}"
    );

    // Faster but wrong: losing NULLs, losing duplicate rows, altered column type
    // and top-level ORDER BY reversal must never be selected.
    let mut m = manifest(
        &template.name,
        "SELECT label FROM customers WHERE id <= greatest(0,least($1,100))",
        &[
            (
                "drop_nulls",
                "SELECT label FROM customers WHERE label IS NOT NULL AND id <= greatest(0,least($1,100))",
            ),
            (
                "distinct",
                "SELECT DISTINCT label FROM customers WHERE id <= greatest(0,least($1,100))",
            ),
        ],
    );
    let report = success(&url, &m);
    for c in report["candidates"].as_array().unwrap() {
        assert_eq!(c["status"], "failed", "{report}");
    }
    m = manifest(
        &template.name,
        "SELECT id FROM customers WHERE id <= greatest(0,least($1,100)) ORDER BY id",
        &[
            (
                "reverse",
                "SELECT id FROM customers WHERE id <= greatest(0,least($1,100)) ORDER BY id DESC",
            ),
            (
                "type",
                "SELECT id::bigint AS id FROM customers WHERE id <= greatest(0,least($1,100)) ORDER BY id",
            ),
        ],
    );
    let report = success(&url, &m);
    for c in report["candidates"].as_array().unwrap() {
        assert_eq!(c["status"], "failed", "{report}");
    }
    let m = manifest(
        &template.name,
        "SELECT id FROM customers WHERE id <= greatest(0,least($1,100))",
        &[(
            "unordered_reverse",
            "SELECT id FROM customers WHERE id <= greatest(0,least($1,100)) ORDER BY id DESC",
        )],
    );
    assert_ne!(success(&url, &m)["candidates"][0]["status"], "failed");

    let m = manifest(
        &template.name,
        "SELECT n FROM typed_data WHERE $1 IS NOT NULL",
        &[(
            "typmod",
            "SELECT n::numeric(20,2) AS n FROM typed_data WHERE $1 IS NOT NULL",
        )],
    );
    assert_eq!(success(&url, &m)["candidates"][0]["status"], "failed");

    // Parsing must not depend on unsafe caller session string settings.
    let m = manifest(
        &template.name,
        r"SELECT 'a\b' AS s,$1 AS n",
        &[("escape", r"SELECT E'a\\b' AS s,$1 AS n")],
    );
    let off_url = format!(
        "{url}{}options=-c%20standard_conforming_strings%3Doff",
        if url.contains('?') { '&' } else { '?' }
    );
    checks_passed(&success(&off_url, &m));

    // Real typed wire values: i64 boundaries, precise decimal, Unicode, DST
    // overlap instants and SQL NULL, plus generated edges and every timed call.
    let typed = "SELECT $1 AS i,$2 AS b,$3 AS n,$4 AS t,$5 AS ts";
    let mut m = manifest(&template.name, typed, &[("typed", typed)]);
    m["postgres"]["parameters"] = json!([{"type":"int"},
        {"type":"nullable","items":{"type":"bigint"}},
        {"type":"nullable","items":{"type":"numeric"}},
        {"type":"nullable","items":{"type":"text"}},
        {"type":"nullable","items":{"type":"timestamptz"}}]);
    m["inputs"]["cases"] = json!([
        {"args":[0,"9223372036854775807","12345678901234567890.001","雪","2024-11-03T01:30:00-04:00"]},
        {"args":[1,"-9223372036854775808","0.10","NULL","2024-11-03T01:30:00-05:00"]},
        {"args":[2,null,null,null,null]}]);
    for s in m["postgres"]["scales"].as_array_mut().unwrap() {
        s["args"] = json!([s["size"], "0", "0.00", "", "2024-03-10T01:59:59-05:00"]);
        s["jitter"] = json!([2, 0, 0, 0, 0]);
    }
    let typed_report = success(&url, &m);
    checks_passed(&typed_report);
    assert!(
        typed_report["original_measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            > 0
    );

    // Side effects and dangerous statements rejected before cloning/execution.
    for bad in [
        "DROP TABLE orders",
        "UPDATE orders SET amount=0",
        "SELECT pg_read_file('/etc/passwd')",
        "SELECT dblink('x','SELECT 1')",
        "SELECT 1; SELECT 2",
        "COPY orders TO PROGRAM 'true'",
        "ALTER SYSTEM SET work_mem='1MB'",
    ] {
        error(
            &url,
            &manifest(&template.name, "SELECT $1 AS n", &[("bad", bad)]),
            4,
            "",
        );
        assert_no_scratch(&mut admin);
    }
    // Read-only is enforced by the server as well as the parser (write-mode
    // transaction side effects compared in full, then always rolled back).
    let mut m = manifest(
        &template.name,
        "UPDATE customers SET label=coalesce(label,'') || 'x' WHERE id=$1 RETURNING id",
        &[
            (
                "same",
                "UPDATE customers SET label=coalesce(label,'') || 'x' WHERE id=$1 RETURNING id",
            ),
            (
                "wrong_state",
                "UPDATE customers SET label=coalesce(label,'') || 'y' WHERE id=$1 RETURNING id",
            ),
        ],
    );
    m["postgres"]["writing"] = json!(true);
    let report = success(&url, &m);
    assert_ne!(report["candidates"][0]["status"], "failed", "{report}");
    assert_eq!(report["candidates"][1]["status"], "failed", "{report}");
    let mut tpl = template_config().connect(NoTls).unwrap();
    assert_eq!(
        tpl.query_one(
            "SELECT count(*) FROM customers WHERE label LIKE '%x' OR label LIKE '%y'",
            &[]
        )
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    drop(tpl);

    // Template with an open connection: refuse, and leave that session alive.
    let mut tpl = template_config().connect(NoTls).unwrap();
    error(
        &url,
        &manifest(&template.name, "SELECT $1 AS n", &[]),
        6,
        "open connections",
    );
    assert_eq!(tpl.query_one("SELECT 7", &[]).unwrap().get::<_, i32>(0), 7);
    drop(tpl);

    // Real statement timeout, followed by database cleanup and no candidate win.
    let mut m = manifest(
        &template.name,
        "SELECT $1 AS n",
        &[(
            "timeout",
            "SELECT count(*) AS n FROM orders a CROSS JOIN orders b WHERE a.id >= $1",
        )],
    );
    m["postgres"]["statement_timeout_ms"] = json!(30);
    let report = success(&url, &m);
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("57014"),
        "{report}"
    );
    assert_no_scratch(&mut admin);

    // Empty *tables* fail clearly, even when a constant original returns rows.
    let m = manifest(&template.name, "SELECT id FROM empty_data WHERE id=$1", &[]);
    error(&url, &m, 4, "is empty");
    assert_no_scratch(&mut admin);

    // Explicit refresh is transactional: a bad dump preserves original data.
    let bad = refresh(
        &url,
        &template.name,
        "DROP TABLE orders; SELECT no_such_column;",
    );
    assert!(!bad.status.success());
    let mut tpl = template_config().connect(NoTls).unwrap();
    assert_eq!(
        tpl.query_one("SELECT count(*) FROM orders", &[])
            .unwrap()
            .get::<_, i64>(0),
        100000
    );
    drop(tpl);
    assert!(
        refresh(
            &url,
            &template.name,
            "CREATE TABLE refreshed (id integer); INSERT INTO refreshed VALUES (1);"
        )
        .status
        .success()
    );
    let m = manifest(
        &template.name,
        "SELECT id FROM inherited_data WHERE id=$1",
        &[],
    );
    error(&url, &m, 4, "inheritance");
    assert_no_scratch(&mut admin);
    eprintln!(
        "SQL contract matrix complete; total {:.3}s; slowest step: writing-query state snapshots/timing",
        start.elapsed().as_secs_f64()
    );
}

#[test]
fn template_cli_refuses_database_management_before_connecting() {
    // No listening server required: the policy rejection must precede connection.
    let out = refresh(
        "postgres://127.0.0.1:1/postgres",
        "snail_tpl_import_guard",
        "ALTER DATABASE postgres SET statement_timeout='1ms'",
    );
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("snail: template "));
}
