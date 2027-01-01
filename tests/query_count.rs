#![cfg(target_os = "macos")]
//! Trusted-test contracts against explicit disposable PostgreSQL servers only.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

static SERVER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn server_lock() -> std::sync::MutexGuard<'static, ()> {
    SERVER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
const BATCH: &str = "async function load(client) { const parents = (await client.query('SELECT id FROM parents ORDER BY id')).rows; return (await client.query('SELECT id, parent_id FROM children WHERE parent_id = ANY($1) ORDER BY id', [parents.map(p => p.id)])).rows; }";
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}
fn fixture(root: &Path) -> PathBuf {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/query-count-fixture");
    assert!(
        fixture.join("node_modules/pg/package.json").is_file(),
        "provision pinned query-count-fixture with npm ci --ignore-scripts before DB tests"
    );
    let repo = root.join("repo");
    copy_tree(&fixture, &repo);
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    repo
}
fn manifest(repo: &Path, template: &str) -> Value {
    json!({"version":1,"kind":"query_count","repo":repo,"test_command":["node","test.cjs"],
        "db_url_env":"DATABASE_URL","code_file":{"path":"src/load.cjs","start_line":1,"end_line":8},
        "candidates":[{"id":"batch","code":BATCH}],"postgres":{"template":template}})
}
fn run(root: &Path, url: Option<&str>, manifest: &Value) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_snail"));
    command
        .arg("--no-usage-log")
        .arg("--workdir")
        .arg(root)
        .env("SNAIL_USAGE_LOG", "off")
        .env("PGHOST", "user-host-sentinel")
        .env("PGDATABASE", "user-db-sentinel")
        .env("PGUSER", "user-sentinel")
        .env("PGPASSWORD", "password-sentinel")
        .env("PGPORT", "1")
        .env("PGSERVICE", "service-sentinel")
        .env("OTHER_DATABASE_URL", "user-url-sentinel")
        .env("DATABASE_URL", "user-url-sentinel")
        .env("NODE_OPTIONS", "--invalid-fixture-option");
    if let Some(url) = url {
        command.args(["--pg-url", url]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(manifest).unwrap())
        .unwrap();
    child.wait_with_output().unwrap()
}
fn import(root: &Path, url: &str, template: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_USAGE_LOG", "off")
        .arg("--workdir")
        .arg(root)
        .args([
            "--pg-url",
            url,
            "pg-template",
            "--template",
            template,
            "--from",
        ])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/query-count-fixture/fixture.sql"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Explicit caller-side fixture provisioning, never a runtime tool action.
    postgres::Client::connect(url, postgres::NoTls)
        .unwrap()
        .batch_execute(&format!(
            "REVOKE CONNECT ON DATABASE {template} FROM PUBLIC"
        ))
        .unwrap();
}
fn drop_template(url: &str, template: &str) {
    let mut client = url
        .parse::<postgres::Config>()
        .unwrap()
        .connect(postgres::NoTls)
        .unwrap();
    client
        .batch_execute(&format!("DROP DATABASE {template}"))
        .unwrap();
}
fn digest(root: &Path) -> Vec<u8> {
    fn visit(root: &Path, hash: &mut Sha256) {
        let mut entries: Vec<_> = fs::read_dir(root).unwrap().map(Result::unwrap).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if entry.file_name() == ".git" {
                continue;
            }
            hash.update(entry.file_name().to_string_lossy().as_bytes());
            if entry.file_type().unwrap().is_dir() {
                visit(&entry.path(), hash);
            } else {
                hash.update(fs::read(entry.path()).unwrap());
                hash.update(
                    format!(
                        "{:?}{:?}",
                        entry.metadata().unwrap().modified().unwrap(),
                        entry.metadata().unwrap().permissions()
                    )
                    .as_bytes(),
                );
            }
        }
    }
    let mut hash = Sha256::new();
    visit(root, &mut hash);
    hash.finalize().to_vec()
}

#[test]
fn query_count_n_plus_one_contract_and_environment_scrub() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: needs explicit throwaway SNAIL_TEST_PG_URL");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    fs::write(repo.join("ignored.txt"), "not copied").unwrap();
    fs::write(repo.join(".gitignore"), "node_modules/\nignored.txt\n").unwrap();
    let before = digest(&repo);
    let template = format!("snail_tpl_query_count_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut m = manifest(&repo, &template);
    let rows = BATCH.replace(
        "const parents =",
        "await client.query('SELECT generate_series(1,100)'); const parents =",
    );
    let unstable = BATCH.replace(
        "const parents =",
        "if(process.cwd().endsWith('-1')) await client.query('SELECT 1'); const parents =",
    );
    m["candidates"] = json!([
        {"id":"batch","code":BATCH}, {"id":"tie","code":BATCH},
        {"id":"broken","code":"async function load(client) { return []; }"},
        {"id":"rows","code":rows}, {"id":"unstable","code":unstable}
    ]);
    let work = root.path().join("run");
    let out = run(&work, Some(&url), &m);
    drop_template(&url, &template);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{BATCH}\n"));
    assert_eq!(
        digest(&repo),
        before,
        "real repository bytes/mtime/mode changed"
    );
    let report: Value =
        serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "batch");
    assert_eq!(report["scratch_cleaned"], true);
    let variants = report["variants"].as_array().unwrap();
    for v in &variants[..3] {
        assert_eq!(v["passed"], true);
    }
    for r in variants[0]["runs"].as_array().unwrap() {
        assert_eq!(r["counts"]["calls"], 6);
        assert_eq!(r["counts"]["rows"], 10);
        assert_eq!(r["counts"]["distinct_statements"], 2);
        assert_eq!(r["counts"]["top_statements"][0]["calls"], 5);
        assert!(
            r["counts"]["top_statements"][0]["statement"]
                .as_str()
                .unwrap()
                .contains("$1")
        );
    }
    for r in variants[1]["runs"].as_array().unwrap() {
        assert_eq!(r["counts"]["calls"], 2);
        assert_eq!(r["counts"]["rows"], 10);
    }
    assert_eq!(variants[3]["passed"], false);
    assert_eq!(variants[4]["passed"], true);
    assert_eq!(variants[4]["runs"][0]["counts"]["rows"], 110);
    assert_eq!(variants[5]["passed"], false);
    assert_eq!(variants[5]["reason"], "nondeterministic query count");
    assert_eq!(variants[5]["runs"][0]["counts"]["calls"], 2);
    assert_eq!(variants[5]["runs"][1]["counts"]["calls"], 3);
    for entry in fs::read_dir(&work).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("repo-copy-")
        {
            assert!(!entry.path().join("ignored.txt").exists());
            assert!(!entry.path().join(".git").exists());
            assert!(
                fs::symlink_metadata(entry.path().join("node_modules"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }
}

#[test]
fn query_count_manifest_safety_refusals_before_connecting() {
    let root = tempfile::tempdir().unwrap();
    let mut m = manifest(Path::new("unavailable"), "snail_tpl_example");
    m.as_object_mut().unwrap().remove("db_url_env");
    let out = run(&root.path().join("missing-env"), None, &m);
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stderr).contains("db_url_env missing"));
    m["db_url_env"] = json!("DATABASE_URL");
    m["test_command"] = json!(["node", "postgres://example:5432/db"]);
    let out = run(&root.path().join("url"), None, &m);
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stderr).contains("a URL in the command"));
    m["test_command"] = json!(["node", "--host=localhost:5432"]);
    assert_eq!(
        run(&root.path().join("host"), None, &m).status.code(),
        Some(4)
    );
    m["test_command"] = json!(["node", "test.cjs"]);
    let out = run(&root.path().join("copy"), None, &m);
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stderr).contains("the repo copy fails"));
    m["timeout_s"] = json!(601);
    assert_eq!(
        run(&root.path().join("timeout"), None, &m).status.code(),
        Some(3)
    );
    m["timeout_s"] = json!(120);
    m["min_relative_gain"] = json!(0.09);
    assert_eq!(
        run(&root.path().join("gain"), None, &m).status.code(),
        Some(3)
    );
    let repo = root.path().join("lexical-repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/load.cjs"),
        "/*\nfunction load() {return [];}\n*/\n",
    )
    .unwrap();
    m["repo"] = json!(repo);
    m["min_relative_gain"] = json!(0.20);
    m["code_file"]["start_line"] = json!(2);
    m["code_file"]["end_line"] = json!(2);
    let out = run(&root.path().join("lexer"), None, &m);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
}

#[test]
fn query_count_refuses_candidate_that_joins_the_following_statement_before_db_work() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    let source = "export const load = (x: number) => x * 2;\n\n+ 1;\n";
    fs::write(repo.join("src/load.ts"), source).unwrap();
    let mut input = manifest(&repo, "snail_tpl_example");
    input["code_file"] = json!({"path":"src/load.ts","start_line":1,"end_line":1});
    input["candidates"] = json!([{"id":"rewrite","code":"const load = (x: number) => 2 * x"}]);
    // No DB URL: a splice check must refuse before DB work or repository copying.
    let work = root.path().join("work");
    let out = run(&work, None, &input);
    let error = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{error}");
    assert!(
        error.contains("the candidate would join the following statement at line 3"),
        "{error}"
    );
    assert!(out.stdout.is_empty());
    assert!(!work.exists());
    assert_eq!(
        fs::read_to_string(repo.join("src/load.ts")).unwrap(),
        source
    );

    input["candidates"][0]["code"] = json!("const load = (x: number) => 2 * x;");
    let out = run(&work, None, &input);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires --pg-url"));
}

#[test]
fn query_count_missing_preload_is_runtime_unavailable() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_OTHER_URL") else {
        eprintln!(
            "SKIP: needs explicit throwaway SNAIL_TEST_PG_OTHER_URL without pg_stat_statements"
        );
        return;
    };
    // The second server is deliberately not preloaded, also serving adoption tests.
    if snail::sql::statements_loaded(&url, false).unwrap() {
        eprintln!("SKIP: missing-preload contract needs a non-preloaded second server");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let m = manifest(&repo, "snail_tpl_not_needed");
    let out = run(&root.path().join("run"), Some(&url), &m);
    assert_eq!(out.status.code(), Some(6));
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("-c shared_preload_libraries=pg_stat_statements")
    );
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_USAGE_LOG", "off")
        .args(["--pg-url", &url, "doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));
    let checks: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        checks
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["check"] == "pg_stat_statements" && c["status"] == "failed")
    );
}

#[test]
fn query_count_wall_timeout_retains_original_and_cleans_clones() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: needs explicit throwaway SNAIL_TEST_PG_URL");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let test = fs::read_to_string(repo.join("test.cjs")).unwrap();
    fs::write(repo.join("timeout-child.cjs"), "require('node:fs').writeFileSync('.snail-child-ready',String(process.pid)); setInterval(()=>{},1000);\n").unwrap();
    fs::write(repo.join("test.cjs"),format!("{test}\nrequire('node:child_process').spawn(process.execPath,['timeout-child.cjs'],{{stdio:'ignore'}}); const detached=require('node:child_process').spawn(process.execPath,['-e','setInterval(()=>{{}},1000)'],{{detached:true,stdio:'ignore'}});detached.unref();require('node:fs').writeFileSync('.snail-detached-ready',String(detached.pid));\n")).unwrap();
    let template = format!("snail_tpl_query_timeout_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    m["timeout_s"] = json!(1);
    let work = root.path().join("run");
    let out = run(&work, Some(&url), &m);
    drop_template(&url, &template);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(report["variants"][0]["passed"], false);
    assert_eq!(
        report["variants"][0]["runs"][0]["reason"],
        "test wall timeout; process group killed"
    );
    assert_eq!(report["scratch_cleaned"], true);
    for entry in fs::read_dir(&work).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("repo-copy-")
        {
            let pid = fs::read_to_string(entry.path().join(".snail-child-ready"))
                .expect("trusted subprocess started before timeout");
            let state = Command::new("/bin/ps")
                .args(["-p", pid.trim(), "-o", "stat="])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            assert!(
                state.trim().is_empty() || state.trim().starts_with('Z'),
                "child process survived timeout: {state}"
            );
        }
    }
    let mut detached = Vec::new();
    let mut alive = Vec::new();
    for entry in fs::read_dir(&work).unwrap() {
        let p = entry.unwrap().path();
        if let Ok(pid) = fs::read_to_string(p.join(".snail-detached-ready")) {
            let state = Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            if state
                .lines()
                .any(|line| !line.trim().is_empty() && !line.trim().starts_with('Z'))
            {
                alive.push(pid.clone());
            }
            detached.push(pid);
        }
    }
    // Always clean fixture leftovers before asserting the regression.
    for pid in &alive {
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
    assert_eq!(detached.len(), 2);
    let reported: Vec<_> = report["variants"][0]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| {
            r["terminated_processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap())
        })
        .collect();
    for pid in &detached {
        assert!(reported.contains(&pid.trim().parse::<u64>().unwrap()));
    }
    assert!(
        alive.is_empty(),
        "detached processes survived timeout: {alive:?}"
    );
}

#[test]
fn query_count_refuses_non_disposable_server_before_test_execution() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_guard_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let other = format!("unrelated_fixture_{}", std::process::id());
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {other}"))
        .unwrap();
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    let out = run(&root.path().join("run"), Some(&url), &m);
    admin
        .batch_execute(&format!("DROP DATABASE {other}"))
        .unwrap();
    drop(admin);
    drop_template(&url, &template);
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a disposable server: 1 other databases")
    );
    assert!(!root.path().join("run/report.json").exists());
}

#[test]
fn query_count_uses_clone_only_unprivileged_login_and_removes_it() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    fs::write(repo.join("role-test.cjs"),r#"
const assert=require('node:assert/strict');const fs=require('node:fs');const {Client}=require('pg');
(async()=>{const url=new URL(process.env.DATABASE_URL);assert.match(url.username,/^snail_qc_/);assert.ok(url.password.length>=48);
const c=new Client({connectionString:url.toString()});await c.connect();try {
const role=(await c.query('SELECT rolsuper,rolcreatedb,rolcreaterole,rolreplication,rolbypassrls FROM pg_roles WHERE rolname=current_user')).rows[0];
assert.ok(Object.values(role).every(v=>v===false));
assert.equal((await c.query("SELECT count(*)::int AS n FROM pg_database WHERE datname<>current_database() AND has_database_privilege(current_user,oid,'CONNECT')")).rows[0].n,0);
assert.equal((await c.query("SELECT has_parameter_privilege(current_user,'pg_stat_statements.track','SET') AS allowed")).rows[0].allowed,false);
await c.query('CREATE TABLE role_contract (id integer)');await c.query('INSERT INTO role_contract VALUES (1)');await c.query('DROP TABLE role_contract');
fs.writeFileSync('.snail-run-role',url.username);
}finally{await c.end();}})().catch(e=>{console.error(e.message);process.exitCode=1;});
"#).unwrap();
    let template = format!("snail_tpl_query_role_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut m = manifest(&repo, &template);
    m["test_command"] = json!(["node", "role-test.cjs"]);
    m["candidates"] = json!([]);
    let work = root.path().join("run");
    let out = run(&work, Some(&url), &m);
    drop_template(&url, &template);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["variants"][0]["passed"], true);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut names = std::collections::BTreeSet::new();
    for e in fs::read_dir(&work).unwrap() {
        let p = e.unwrap().path();
        if let Ok(role) = fs::read_to_string(p.join(".snail-run-role")) {
            assert!(names.insert(role.clone()));
            assert!(
                !admin
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)",
                        &[&role]
                    )
                    .unwrap()
                    .get::<_, bool>(0)
            );
        }
    }
    assert_eq!(names.len(), 2);
}
#[test]
fn query_count_refuses_login_with_connect_to_another_database() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_acl_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .batch_execute("GRANT CONNECT ON DATABASE postgres TO PUBLIC")
        .unwrap();
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    let out = run(&root.path().join("run"), Some(&url), &m);
    admin
        .batch_execute("REVOKE CONNECT ON DATABASE postgres FROM PUBLIC")
        .unwrap();
    drop(admin);
    drop_template(&url, &template);
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("run role has CONNECT on another database")
    );
}

#[test]
fn query_count_sweeps_only_old_marked_inactive_roles_after_clones() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_sweep_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let owner: u32 = admin
        .query_one("SELECT current_user::regrole::oid", &[])
        .unwrap()
        .get(0);
    let old = format!("snail_qc_{}_1_0123456789abcdef", std::process::id());
    let unrelated = format!("snail_qc_{}_2_fedcba9876543210", std::process::id());
    let clone = format!("snail_run_{}_1", std::process::id());
    admin.batch_execute(&format!("CREATE ROLE {old} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS; COMMENT ON ROLE {old} IS 'snail query-count role v1 owner {owner}'; CREATE ROLE {unrelated} NOLOGIN; COMMENT ON ROLE {unrelated} IS 'fixture-owned role'")).unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {clone}"))
        .unwrap();
    admin
        .batch_execute(&format!("GRANT CONNECT ON DATABASE {clone} TO {old}"))
        .unwrap();
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    let out = run(&root.path().join("run"), Some(&url), &m);
    let old_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)",
            &[&old],
        )
        .unwrap()
        .get(0);
    let unrelated_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)",
            &[&unrelated],
        )
        .unwrap()
        .get(0);
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {clone}"))
        .unwrap();
    admin
        .batch_execute(&format!("DROP ROLE IF EXISTS {old}; DROP ROLE {unrelated}"))
        .unwrap();
    drop(admin);
    drop_template(&url, &template);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!old_exists);
    assert!(unrelated_exists);
}
#[test]
fn query_count_signals_remove_the_live_role_and_clone() {
    use std::io::{BufRead, BufReader};
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    for (signal, code) in [("INT", 130), ("TERM", 143)] {
        let root = tempfile::tempdir().unwrap();
        let repo = fixture(root.path());
        fs::write(repo.join("hold.cjs"), "setInterval(()=>{},1000);\n").unwrap();
        let template = format!(
            "snail_tpl_query_signal_{}_{}",
            signal.to_lowercase(),
            std::process::id()
        );
        import(&root.path().join("setup"), &url, &template);
        let mut m = manifest(&repo, &template);
        m["test_command"] = json!(["node", "hold.cjs"]);
        m["candidates"] = json!([]);
        let work = root.path().join("run");
        let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
            .args([
                "--no-usage-log",
                "--pg-progress",
                "--pg-url",
                &url,
                "--workdir",
            ])
            .arg(&work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(serde_json::to_string(&m).unwrap().as_bytes())
            .unwrap();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let clone = line
            .trim()
            .strip_prefix("snail: query-count clone ready: ")
            .expect("live-role readiness event")
            .to_owned();
        let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        let prefix = format!("snail_qc_{}_", child.id());
        let roles = admin
            .query(
                "SELECT rolname FROM pg_roles WHERE left(rolname,length($1))=$1",
                &[&prefix],
            )
            .unwrap();
        assert_eq!(roles.len(), 1);
        let role: String = roles[0].get(0);
        assert!(
            Command::new("kill")
                .args(["-s", signal, &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let out = child.wait_with_output().unwrap();
        let remains:bool=admin.query_one("SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1) OR EXISTS(SELECT 1 FROM pg_database WHERE datname=$2)",&[&role,&clone]).unwrap().get(0);
        drop(admin);
        drop_template(&url, &template);
        assert_eq!(out.status.code(), Some(code));
        assert!(!remains, "signal left its clone/login role");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn query_count_refuses_public_statistics_parameter_permissions() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_parameter_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .batch_execute("GRANT SET ON PARAMETER pg_stat_statements.track TO PUBLIC")
        .unwrap();
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    let out = run(&root.path().join("run"), Some(&url), &m);
    admin
        .batch_execute("REVOKE SET ON PARAMETER pg_stat_statements.track FROM PUBLIC")
        .unwrap();
    drop(admin);
    drop_template(&url, &template);
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("run role can change pg_stat_statements.track")
    );
}

#[test]
fn query_count_disqualifies_tracking_reset_and_cross_database_candidates() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_integrity_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let tracking=BATCH.replace("const parents =","await client.query('SET pg_stat_statements.track=none');for(let i=0;i<20;i++)await client.query('SELECT 1');await client.query('SET pg_stat_statements.track=top');const parents =");
    let reset=BATCH.replace("const parents =","for(let i=0;i<20;i++)await client.query('SELECT 1');await client.query(\"SELECT pg_stat_statements_reset(0::oid,(SELECT oid FROM pg_database WHERE datname=current_database()),0::bigint)\");const parents =");
    let cross=BATCH.replace("const parents =","const {Client}=require('pg');const otherUrl=new URL(process.env.DATABASE_URL);otherUrl.pathname='/postgres';const other=new Client({connectionString:otherUrl.toString()});await other.connect();try{for(let i=0;i<20;i++)await other.query('SELECT 1');}finally{await other.end();}const parents =");
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([{"id":"tracking-change","code":tracking},{"id":"scoped-reset","code":reset},{"id":"other-database","code":cross}]);
    let work = root.path().join("run");
    let out = run(&work, Some(&url), &m);
    drop_template(&url, &template);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(report["variants"][0]["passed"], true);
    for i in 1..4 {
        assert_eq!(report["variants"][i]["passed"], false);
    }
}
#[test]
fn query_count_refuses_templates_with_public_reset_execution() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_reset_acl_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut cfg: postgres::Config = url.parse().unwrap();
    cfg.dbname(&template);
    let mut admin = cfg.connect(postgres::NoTls).unwrap();
    admin
        .batch_execute("CREATE EXTENSION pg_stat_statements")
        .unwrap();
    for row in admin
        .query(
            "SELECT oid::regprocedure::text FROM pg_proc WHERE proname='pg_stat_statements_reset'",
            &[],
        )
        .unwrap()
    {
        let function: String = row.get(0);
        admin
            .batch_execute(&format!("GRANT EXECUTE ON FUNCTION {function} TO PUBLIC"))
            .unwrap();
    }
    drop(admin);
    let mut m = manifest(&repo, &template);
    m["candidates"] = json!([]);
    let out = run(&root.path().join("run"), Some(&url), &m);
    drop_template(&url, &template);
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("run role can execute pg_stat_statements_reset")
    );
}

#[test]
fn query_count_normal_exit_cleans_detached_children_not_unrelated_processes() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    fs::write(repo.join("orphan-test.cjs"),"const c=require('node:child_process').spawn(process.execPath,['-e','setInterval(()=>{},1000)'],{detached:true,stdio:'ignore'});c.unref();require('node:fs').writeFileSync('.snail-detached-ready',String(c.pid));\n").unwrap();
    let template = format!("snail_tpl_query_normal_child_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let mut m = manifest(&repo, &template);
    m["test_command"] = json!(["node", "orphan-test.cjs"]);
    m["candidates"] = json!([]);
    let mut unrelated = Command::new("node")
        .args(["-e", "setInterval(()=>{},1000)"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let work = root.path().join("run");
    let out = run(&work, Some(&url), &m);
    let untouched = unrelated.try_wait().unwrap().is_none();
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    drop_template(&url, &template);
    assert!(untouched, "cleanup signalled an unrelated process");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
    for run in report["variants"][0]["runs"].as_array().unwrap() {
        assert_eq!(run["exit_code"], 0);
        assert_eq!(run["passed"], false);
        assert_eq!(run["reason"], "test left detached processes; killed");
        assert_eq!(run["terminated_processes"].as_array().unwrap().len(), 1);
    }
    for entry in fs::read_dir(&work).unwrap() {
        let copy = entry.unwrap().path();
        if let Ok(pid) = fs::read_to_string(copy.join(".snail-detached-ready")) {
            let state = Command::new("/bin/ps")
                .args(["-p", pid.trim(), "-o", "stat="])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            assert!(state.trim().is_empty() || state.trim().starts_with('Z'));
            assert!(copy.join(".snail-process-cleanup.json").exists());
        }
    }
}

#[test]
fn parallel_query_count_runs_publish_restricted_clones_before_connect_checks() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_query_parallel_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let m = manifest(&repo, &template);
    let first = root.path().join("first");
    let second = root.path().join("second");
    let barrier = std::sync::Barrier::new(3);
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            barrier.wait();
            run(&first, Some(&url), &m)
        });
        let b = scope.spawn(|| {
            barrier.wait();
            run(&second, Some(&url), &m)
        });
        barrier.wait();
        (a.join().unwrap(), b.join().unwrap())
    });
    drop_template(&url, &template);
    assert!(
        a.status.success(),
        "first: {}",
        String::from_utf8_lossy(&a.stderr)
    );
    assert!(
        b.status.success(),
        "second: {}",
        String::from_utf8_lossy(&b.stderr)
    );
    for work in [first, second] {
        let report: Value =
            serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
        assert_eq!(report["decision"]["winner"], "batch");
        assert_eq!(report["scratch_cleaned"], true);
    }
}

#[test]
fn dependency_links_do_not_consume_the_repository_copy_budget() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("node_modules")).unwrap();
    fs::write(
        repo.join("src/load.cjs"),
        "function load() { return []; }\n",
    )
    .unwrap();
    fs::write(repo.join("test.cjs"), "require('./src/load.cjs');\n").unwrap();
    // Sparse data is a size contract, not a large memory/disk workload.
    fs::File::create(repo.join("node_modules/large.dat"))
        .unwrap()
        .set_len(513 * 1024 * 1024)
        .unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    let mut m = manifest(&repo, "snail_tpl_unused");
    m["code_file"] = json!({"path":"src/load.cjs","start_line":1,"end_line":1});
    m["candidates"] = json!([]);
    let out = run(&root.path().join("default-link"), None, &m);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires --pg-url"));
    fs::create_dir(repo.join("vendor")).unwrap();
    fs::File::create(repo.join("vendor/large.dat"))
        .unwrap()
        .set_len(513 * 1024 * 1024)
        .unwrap();
    m["link_readonly"] = json!(["vendor"]);
    let out = run(&root.path().join("explicit-link"), None, &m);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for path in ["src", "src/deps"] {
        fs::create_dir_all(repo.join(path)).unwrap();
        m["link_readonly"] = json!([path]);
        let out = run(&root.path().join(path.replace('/', "-")), None, &m);
        assert_eq!(out.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&out.stderr).contains("code_file"));
    }
}

#[test]
fn query_count_replacements_preserve_export_and_method_context() {
    let _lock = server_lock();
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: needs explicit throwaway SNAIL_TEST_PG_URL");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let repo = fixture(root.path());
    let template = format!("snail_tpl_count_context_{}", std::process::id());
    import(&root.path().join("setup"), &url, &template);
    let original = fs::read_to_string(repo.join("src/load.cjs"))
        .unwrap()
        .lines()
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");
    let test = fs::read_to_string(repo.join("test.cjs")).unwrap();
    for (index, (prefix, header, suffix, path, loader, start)) in [
        ("", "export async function load(client) {", "\nexport const other = 17;\n", "src/load.mjs", "const { load } = require('./src/load.mjs');", 1),
        ("", "export const load = async (client) => {", "\nexport const other = 17;\n", "src/load.mjs", "const { load } = require('./src/load.mjs');", 1),
        ("", "export default async function(client) {", "\nexport const other = 17;\n", "src/load.mjs", "const load = require('./src/load.mjs').default;", 1),
        ("class Loader {\n", "static async load(client) {", "\n static other() { return 17; }\n}\nmodule.exports = { load: client => Loader.load(client), other: Loader.other() };\n", "src/load.cjs", "const { load } = require('./src/load.cjs');", 2),
    ].into_iter().enumerate() {
        let body = original.replacen("async function load(client) {", header, 1);
        let source = format!("{prefix}{body}{suffix}");
        fs::write(repo.join(path), &source).unwrap();
        let mut test = test.replace("const { load } = require('./src/load.cjs');", loader);
        test.push_str(&format!("\nassert.equal(require('./{path}').other, 17);\n"));
        fs::write(repo.join("test.cjs"), test).unwrap();
        let mut m = manifest(&repo, &template);
        m["code_file"] = json!({"path":path,"start_line":start,"end_line":start+7});
        if header.starts_with("export const ") {
            m["candidates"][0]["code"] = json!(BATCH.replacen(
                "async function load(client) {",
                "const load = async (client) => {",
                1,
            ));
        }
        let work = root.path().join(format!("context-{index}"));
        let out = run(&work, Some(&url), &m);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report: Value = serde_json::from_slice(&fs::read(work.join("report.json")).unwrap()).unwrap();
        assert_eq!(report["decision"]["winner"], "batch", "{report:#}");
        assert_eq!(fs::read_to_string(repo.join(path)).unwrap(), source);
        for entry in fs::read_dir(work).unwrap().map(Result::unwrap) {
            if entry.file_name().to_string_lossy().starts_with("repo-copy-") {
                let replacement = fs::read_to_string(entry.path().join(path)).unwrap();
                assert!(replacement.starts_with(prefix));
                assert!(replacement.ends_with(suffix));
            }
        }
    }
    drop_template(&url, &template);
}
