//! Review regressions use only the public generated fixture and an explicit server.
use postgres::{Client, NoTls};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Mutex, MutexGuard};
static SERVER_LOCK: Mutex<()> = Mutex::new(());
use std::process::{Command, Output, Stdio};

struct Fixture {
    url: String,
    name: String,
    _lock: MutexGuard<'static, ()>,
}
impl Fixture {
    fn new(label: &str) -> Option<Self> {
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP SQL review {label}: SNAIL_TEST_PG_URL unset");
            return None;
        };
        let lock = SERVER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let name = format!("snail_tpl_review_{}_{}", label, std::process::id());
        let f = Self {
            url,
            name,
            _lock: lock,
        };
        let w = tempfile::tempdir().unwrap();
        let dump = w.path().join("data.sql");
        std::fs::write(&dump, include_str!("fixtures/postgres.sql")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_snail"))
            .args([
                "--workdir",
                w.path().to_str().unwrap(),
                "--pg-url",
                &f.url,
                "pg-template",
                "--template",
                &f.name,
                "--from",
                dump.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        Some(f)
    }
    fn manifest(&self, original: &str, candidates: &[(&str, &str)]) -> Value {
        json!({"version":1,"language":"sql","original":{"code":original},"candidates":candidates.iter().map(|(id,code)|json!({"id":id,"code":code,"source":"agent"})).collect::<Vec<_>>(),"inputs":{"cases":[{"args":[12]}],"seed":42},"postgres":{"template":self.name,"parameters":[{"type":"int"}],"scales":[{"size":10,"args":[10],"jitter":[2]},{"size":30,"args":[30],"jitter":[2]},{"size":60,"args":[60],"jitter":[2]}]}})
    }
    fn evaluate(&self, m: &Value) -> Value {
        let (out, report) = run(&self.url, m, &[]);
        assert!(out.status.success(), "{out:?}");
        report.unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut c) = Client::connect(&self.url, NoTls) {
            let _ = c.batch_execute(&format!("DROP DATABASE IF EXISTS \"{}\"", self.name));
        }
    }
}
fn run(url: &str, m: &Value, extra: &[&str]) -> (Output, Option<Value>) {
    let w = tempfile::tempdir().unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            w.path().to_str().unwrap(),
            "--mode",
            "quick",
            "--pg-url",
            url,
        ])
        .args(extra)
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
    let out = c.wait_with_output().unwrap();
    let r = std::fs::read(w.path().join("report.json"))
        .ok()
        .map(|v| serde_json::from_slice(&v).unwrap());
    (out, r)
}

#[test]
fn array_prefix_rewrite_is_rejected_without_large_explicit_or_timed_arrays() {
    let Some(f) = Fixture::new("arrays") else {
        return;
    };
    let mut m=f.manifest("SELECT (SELECT sum(v) FROM (SELECT unnest($1) AS v) a) AS s WHERE (SELECT count(*) FROM orders WHERE id >= $2)>=0",&[("first_four","SELECT CASE WHEN coalesce($1[1],$1[2],$1[3],$1[4]) IS NULL THEN NULL::bigint ELSE coalesce($1[1],0)::bigint+coalesce($1[2],0)+coalesce($1[3],0)+coalesce($1[4],0) END AS s")]);
    m["postgres"]["parameters"] =
        json!([{"type":"array","items":{"type":"nullable","items":{"type":"int"}}},{"type":"int"}]);
    m["inputs"]["cases"] = json!([{"args":[[1,2,3],0]}]);
    for s in m["postgres"]["scales"].as_array_mut().unwrap() {
        s["args"] = json!([[1, 2, 3, 4], 1]);
        s["jitter"] = json!([0, 2]);
    }
    let r = f.evaluate(&m);
    assert_eq!(
        r["candidates"][0]["status"], "failed",
        "review proof must fail, not merely miss a timing threshold: {r}"
    );
    assert_eq!(r["decision"]["winner"], "original");
    assert!(
        r["candidates"][0]["measurements"]["timed_calls_checked"]
            .as_u64()
            .unwrap()
            == 0
    );
}

#[test]
fn remote_plaintext_is_refused_before_connection_without_leaking_password() {
    let m = json!({"version":1,"language":"sql","original":{"code":"SELECT $1 AS n"},"candidates":[],"inputs":{"cases":[]},"postgres":{"template":"snail_tpl_remote","parameters":[{"type":"int"}],"scales":[{"size":1,"args":[1],"jitter":[1]},{"size":2,"args":[2],"jitter":[1]},{"size":3,"args":[3],"jitter":[1]}]}});
    let (out, r) = run(
        "postgres://tool:password_must_not_leak@192.0.2.1/postgres",
        &m,
        &[],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(r.is_none());
    assert!(out.stdout.is_empty());
    let e = String::from_utf8_lossy(&out.stderr);
    assert!(e.contains("--pg-allow-remote-plaintext"), "{e}");
    assert!(!e.contains("password_must_not_leak"));
}

#[test]
fn order_peers_allow_legal_tiebreaks_but_not_different_group_order() {
    let Some(f) = Fixture::new("peers") else {
        return;
    };
    let r=f.evaluate(&f.manifest("SELECT id,label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY label",&[("legal_peers","SELECT id,label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY label,id DESC"),("wrong_groups","SELECT id,label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY label DESC")]));
    assert_ne!(r["candidates"][0]["status"], "failed", "{r}");
    assert_eq!(r["candidates"][1]["status"], "failed");
    assert_eq!(
        r["postgres"]["ordering_policy"],
        "ordered peer groups; multiset within equal output keys"
    );
    assert!(r["postgres"]["order_note"].is_null());
    for (original, candidate) in [
        (
            "SELECT id,label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY 2",
            "SELECT id,label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY label,id DESC",
        ),
        (
            "SELECT c.id,c.label AS textlabel FROM customers c WHERE id<=greatest(1,least($1,100)) ORDER BY c.label",
            "SELECT c.id,c.label AS textlabel FROM customers c WHERE id<=greatest(1,least($1,100)) ORDER BY c.label,c.id DESC",
        ),
    ] {
        let r = f.evaluate(&f.manifest(original, &[("peers", candidate)]));
        assert_ne!(r["candidates"][0]["status"], "failed", "{r}");
        assert!(r["postgres"]["order_note"].is_null());
    }
}
#[test]
fn order_hidden_keys_keep_exact_order_and_report_the_conservative_note() {
    let Some(f) = Fixture::new("hiddenkeys") else {
        return;
    };
    let r = f.evaluate(&f.manifest(
        "SELECT label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY id",
        &[(
            "reverse",
            "SELECT label FROM customers WHERE id<=greatest(1,least($1,100)) ORDER BY id DESC",
        )],
    ));
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert_eq!(
        r["postgres"]["order_note"],
        "order not total: peers compared exactly"
    );
}

struct Databases {
    url: String,
    names: Vec<String>,
}
impl Drop for Databases {
    fn drop(&mut self) {
        if let Ok(mut c) = Client::connect(&self.url, NoTls) {
            for n in &self.names {
                assert!(n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
                let _ = c.batch_execute(&format!("DROP DATABASE IF EXISTS \"{n}\""));
            }
        }
    }
}
fn database_exists(c: &mut Client, name: &str) -> bool {
    c.query_one(
        "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname=$1)",
        &[&name],
    )
    .unwrap()
    .get(0)
}
fn signal_cleanup(signal: &str, expected: i32) {
    let Some(f) = Fixture::new(if expected == 130 { "sigint" } else { "sigterm" }) else {
        return;
    };
    let m = f.manifest(
        "SELECT count(*) AS n FROM orders a CROSS JOIN orders b WHERE a.id >= $1",
        &[],
    );
    let w = tempfile::tempdir().unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            w.path().to_str().unwrap(),
            "--mode",
            "quick",
            "--pg-url",
            &f.url,
            "--pg-progress",
        ])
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
    let mut stderr = BufReader::new(c.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let name = line
        .trim()
        .strip_prefix("snail: postgres scratch ready: ")
        .unwrap_or_else(|| panic!("readiness event before signal; got {line:?}"))
        .to_owned();
    let _cleanup = Databases {
        url: f.url.clone(),
        names: vec![name.clone()],
    };
    assert!(
        Command::new("kill")
            .args(["-s", signal, &c.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let out = c.wait_with_output().unwrap();
    let mut admin = Client::connect(&f.url, NoTls).unwrap();
    assert!(
        !database_exists(&mut admin, &name),
        "{signal} left scratch {name}"
    );
    assert_eq!(out.status.code(), Some(expected), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(!w.path().join("report.json").exists());
}
#[test]
fn cleanup_signal_int_drops_scratch_before_exit() {
    signal_cleanup("INT", 130);
}
#[test]
fn cleanup_signal_term_drops_scratch_before_exit() {
    signal_cleanup("TERM", 143);
}
#[test]
fn cleanup_sweep_only_old_inactive_exactly_named_tool_clones() {
    let Some(f) = Fixture::new("sweep") else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let old = now - 7_200_000_000_000;
    struct Role {
        url: String,
        name: String,
    }
    impl Drop for Role {
        fn drop(&mut self) {
            if let Ok(mut admin) = Client::connect(&self.url, NoTls) {
                let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.name));
            }
        }
    }
    for prefix in ["snail_run_", "codeopt_run_"] {
        let role = Role {
            url: f.url.clone(),
            name: format!("snail_sweep_other_owner_{}", std::process::id()),
        };
        let mut admin = Client::connect(&f.url, NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE ROLE {} NOLOGIN", role.name))
            .unwrap();
        // Declared after the role so databases are removed first, also on panic.
        let names = vec![
            format!("{prefix}{}_{}", std::process::id(), old),
            format!("{prefix}{}_{}", std::process::id(), old + 1),
            format!("{prefix}{}_{}", std::process::id(), now),
            format!("{prefix}not_a_timestamp_{}", std::process::id()),
            format!("review_other_{}", std::process::id()),
            format!("{prefix}{}_{}", std::process::id(), old + 2),
        ];
        let _cleanup = Databases {
            url: f.url.clone(),
            names: names.clone(),
        };
        for n in &names {
            admin
                .batch_execute(&format!("CREATE DATABASE \"{n}\" TEMPLATE \"{}\"", f.name))
                .unwrap();
        }
        admin
            .batch_execute(&format!(
                "ALTER DATABASE \"{}\" OWNER TO {}",
                names[5], role.name
            ))
            .unwrap();
        let mut cfg: postgres::Config = f.url.parse().unwrap();
        cfg.dbname(&names[1]);
        let mut connected = cfg.connect(NoTls).unwrap();
        let pid: i32 = connected
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        f.evaluate(&f.manifest("SELECT $1 AS n", &[]));
        assert!(
            !database_exists(&mut admin, &names[0]),
            "old inactive clone was not swept"
        );
        for name in &names[1..] {
            assert!(database_exists(&mut admin, name), "must preserve {name}");
        }
        assert_eq!(
            connected
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get::<_, i32>(0),
            pid
        );
    }
}

#[test]
fn phase_two_cte_insert_temporal_json_and_parameter_contracts() {
    let Some(f) = Fixture::new("shapes") else {
        return;
    };
    let trim = "SELECT n FROM (VALUES ($1, ' x '), ($1, ' y ')) AS t(n, label)
        WHERE btrim(label) = 'x' AND ltrim(label) = 'x ' AND rtrim(label) = ' x'
        AND trim(FROM label) = 'x' AND trim(LEADING FROM label) = 'x '
        AND trim(TRAILING ' ' FROM label) = ' x' AND trim(BOTH ' ' FROM label) = 'x'";
    let r = f.evaluate(&f.manifest(trim, &[("expected", "SELECT $1 AS n")]));
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
        "{r}"
    );

    let json_time = "SELECT id, date_trunc('day', TIMESTAMP '2024-03-10 01:59:59') AS d, EXTRACT(year FROM DATE '2024-01-01') AS y, age(DATE '2024-03-01', DATE '2024-02-01') AS a, make_interval(days => 2) AS i, to_char(DATE '2024-01-01','YYYY-MM-DD') AS s, to_date('2024-01-01','YYYY-MM-DD') AS v, TIMESTAMP '2024-01-01 00:00:00' AT TIME ZONE 'UTC' AS z, jsonb_build_object('id',id)->>'id' AS j, '{\"a\":1}'::jsonb @> '{\"a\":1}'::jsonb AS contains FROM orders WHERE id<=greatest(0,least($1,50))";
    for code in [
        json_time,
        "SELECT jsonb_agg(id ORDER BY id) AS b, json_agg(id ORDER BY id) AS j FROM orders WHERE id<=greatest(0,least($1,50))",
        "SELECT v FROM jsonb_path_query('[1,2,3]'::jsonb,'$[*]') AS t(v) WHERE $1 IS NOT NULL",
    ] {
        let nested = format!(
            "WITH a AS (WITH b AS ({code}) SELECT * FROM b), c AS (SELECT * FROM a) SELECT * FROM c"
        );
        let r = f.evaluate(&f.manifest(code, &[("cte", &nested)]));
        assert_eq!(
            r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
            "{r}"
        );
    }
    let original = "INSERT INTO empty_data(id) VALUES($1) RETURNING 1 AS n";
    let good = "INSERT INTO empty_data(id) SELECT $1 RETURNING 1 AS n";
    let bad = "INSERT INTO empty_data(id) VALUES($1+1) RETURNING 1 AS n";
    let mut m = f.manifest(original, &[("select", good), ("different_state", bad)]);
    m["postgres"]["writing"] = json!(true);
    let r = f.evaluate(&m);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
        "{r}"
    );
    assert_eq!(r["candidates"][1]["status"], "failed", "{r}");
    assert!(
        r["candidates"][1]["reason"]
            .as_str()
            .unwrap()
            .contains("state"),
        "{r}"
    );
    let cte = "WITH changed AS (INSERT INTO empty_data(id) VALUES($1) RETURNING id), selected AS (SELECT id FROM changed) SELECT * FROM selected";
    m = f.manifest(
        cte,
        &[(
            "direct",
            "INSERT INTO empty_data(id) VALUES($1) RETURNING id",
        )],
    );
    m["postgres"]["writing"] = json!(true);
    let r = f.evaluate(&m);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
        "{r}"
    );
    let sum = (1..=64)
        .map(|i| format!("${i}::bigint"))
        .collect::<Vec<_>>()
        .join("+");
    let code = format!("SELECT {sum} AS n");
    m = f.manifest(&code, &[("same", &code)]);
    m["postgres"]["max_parameters"] = json!(64);
    m["postgres"]["parameters"] = json!(vec![json!({"type":"int"}); 64]);
    m["inputs"]["cases"] = json!([{"args":vec![1;64]}]);
    for scale in m["postgres"]["scales"].as_array_mut().unwrap() {
        scale["args"] = json!(vec![1; 64]);
        scale["jitter"] = json!(vec![2; 64]);
    }
    let r = f.evaluate(&m);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
        "{r}"
    );
    let mut config: postgres::Config = f.url.parse().unwrap();
    config.dbname(&f.name);
    let n: i64 = config
        .connect(NoTls)
        .unwrap()
        .query_one("SELECT count(*) FROM empty_data", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 0, "template changed");
}
