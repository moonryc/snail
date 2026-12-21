//! CLI adoption contracts; every invocation uses an isolated, explicit journal.
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Instant;

fn run(root: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root)
        .args(args)
        .env("SNAIL_USAGE_LOG", root.join("usage.jsonl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn doctor_is_bounded_structured_and_does_not_need_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let out = run(dir.path(), &["doctor", "--json"], "");
    assert!(start.elapsed().as_secs_f64() < 10.);
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(checks.len(), 5);
    for name in ["workdir_write", "cache_permissions", "usage_permissions"] {
        assert_eq!(
            checks.iter().find(|v| v["check"] == name).unwrap()["status"],
            "ok"
        );
    }
    #[cfg(target_os = "macos")]
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(out.status.code(), Some(7));
    assert!(
        !checks
            .iter()
            .any(|c| c["check"].as_str().unwrap().starts_with("postgres"))
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2); // journal + lock only
}

#[test]
fn doctor_reports_bad_storage_and_optional_database_without_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    fs::write(&blocked, "not a directory").unwrap();
    let start = Instant::now();
    let out = run(
        dir.path(),
        &[
            "--workdir",
            blocked.to_str().unwrap(),
            "doctor",
            "--json",
            "--pg-url",
            "postgres://user:SECRET_URL_SENTINEL@127.0.0.1:1/postgres",
        ],
        "",
    );
    assert!(start.elapsed().as_secs_f64() < 10.);
    assert_eq!(out.status.code(), Some(7));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("SECRET_URL_SENTINEL"));
    let checks: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(checks.len(), 8);
    for name in ["workdir_write", "postgres_reach", "postgres_createdb"] {
        assert_eq!(
            checks.iter().find(|v| v["check"] == name).unwrap()["status"],
            "failed"
        );
    }
}

#[test]
fn journal_never_contains_source_paths_names_urls_or_error_text() {
    let dir = tempfile::tempdir().unwrap();
    let input = json!({"version":1,"language":"js","original":{"code":"function SOURCE_SENTINEL(x){return x}","entry":"SOURCE_SENTINEL"},"candidates":[],"inputs":{"cases":[{"name":"NAME_SENTINEL","args":["/PATH_SENTINEL"]}]}}).to_string();
    let out = run(dir.path(), &["--workdir", "run", "--mode", "quick"], &input);
    let text = fs::read_to_string(dir.path().join("usage.jsonl")).unwrap();
    for sentinel in [
        "SOURCE_SENTINEL",
        "PATH_SENTINEL",
        "NAME_SENTINEL",
        "function",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!text.contains(sentinel), "journal leaked sentinel");
    }
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(v["exit_code"], out.status.code().unwrap());
    assert_eq!(v["language"], "js");
    assert_eq!(v["manifest_hash"].as_str().unwrap().len(), 64);
    assert_eq!(v.as_object().unwrap().len(), 10);
    assert!(v["wall_ms"].is_number());
}

#[test]
fn journal_opt_out_and_logging_failure_preserve_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        dir.path(),
        &["--no-usage-log", "--workdir", "run"],
        "bad JSON",
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(!dir.path().join("usage.jsonl").exists());
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(dir.path())
        .env("SNAIL_USAGE_LOG", "off")
        .args(["--workdir", "run"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(!dir.path().join("usage.jsonl").exists());
    fs::create_dir(dir.path().join("usage.jsonl")).unwrap();
    assert_eq!(
        run(dir.path(), &["--workdir", "run"], "bad JSON")
            .status
            .code(),
        Some(3)
    );
}

#[test]
fn doctor_postgres_catalog_rights_on_explicit_throwaway_server() {
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: needs explicit throwaway SNAIL_TEST_PG_URL");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["doctor", "--json", "--pg-url", &url], "");
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    for name in ["postgres_reach", "postgres_createdb"] {
        assert_eq!(
            checks.iter().find(|v| v["check"] == name).unwrap()["status"],
            "ok"
        );
    }
    let config: postgres::Config = url.parse().unwrap();
    let mut client = config.connect(postgres::NoTls).unwrap();
    let role = format!("snail_doctor_fixture_{}", std::process::id());
    client
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'snail_doctor_fixture_only' NOCREATEDB NOSUPERUSER; GRANT CONNECT ON DATABASE postgres TO {role}"
        ))
        .unwrap();
    let limited = format!(
        "postgres://{role}:snail_doctor_fixture_only@127.0.0.1:{}/postgres",
        config.get_ports()[0]
    );
    let out = run(dir.path(), &["doctor", "--json", "--pg-url", &limited], "");
    client
        .batch_execute(&format!(
            "REVOKE CONNECT ON DATABASE postgres FROM {role}; DROP ROLE {role}"
        ))
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        checks
            .iter()
            .find(|v| v["check"] == "pg_stat_statements")
            .unwrap()["status"],
        "ok"
    );
    assert_eq!(
        checks
            .iter()
            .find(|v| v["check"] == "postgres_reach")
            .unwrap()["status"],
        "ok"
    );
    assert_eq!(
        checks
            .iter()
            .find(|v| v["check"] == "postgres_createdb")
            .unwrap()["status"],
        "failed"
    );
}

#[test]
fn missing_node_reports_path_count_and_skips_dependent_sandbox_check() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("PATH", "")
        .env("SNAIL_USAGE_LOG", "off")
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let node = checks.iter().find(|c| c["check"] == "node").unwrap();
    assert_eq!(node["status"], "failed");
    assert!(
        node["detail"]
            .as_str()
            .unwrap()
            .contains("node not found on PATH (searched: 1)")
    );
    let sandbox = checks.iter().find(|c| c["check"] == "sandbox").unwrap();
    assert_eq!(sandbox["status"], "skipped");
    assert_eq!(sandbox["detail"], "node not found");
    {
        let input = json!({"version":1,"language":"js","original":{"code":"function f(x){return x}","entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[1]}]}});
        let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
            .env("PATH", "")
            .env("SNAIL_USAGE_LOG", "off")
            .arg("--workdir")
            .arg(dir.path().join("run"))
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
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(6));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("node not found on PATH (searched: 1)")
        );
    }
    drop(dir);
}

#[test]
fn journal_defaults_follow_xdg_then_home_and_explicit_override_or_off() {
    let root = tempfile::tempdir().unwrap();
    for mode in [
        "xdg",
        "xdg-no-home",
        "home",
        "empty-xdg",
        "relative-xdg",
        "override",
        "off",
        "no-home",
    ] {
        let dir = root.path().join(mode);
        fs::create_dir(&dir).unwrap();
        let home = dir.join("home");
        let state = dir.join("state");
        let explicit = dir.join("explicit.jsonl");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_snail"));
        cmd.current_dir(&dir)
            .env_remove("SNAIL_USAGE_LOG")
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .args(["--workdir", "run"])
            .stdin(Stdio::null());
        if mode != "no-home" && mode != "xdg-no-home" {
            cmd.env("HOME", &home);
        }
        match mode {
            "xdg" | "xdg-no-home" => {
                cmd.env("XDG_STATE_HOME", &state);
            }
            "empty-xdg" => {
                cmd.env("XDG_STATE_HOME", "");
            }
            "relative-xdg" => {
                cmd.env("XDG_STATE_HOME", "relative-state");
            }
            "override" => {
                cmd.env("XDG_STATE_HOME", &state)
                    .env("SNAIL_USAGE_LOG", &explicit);
            }
            "off" => {
                cmd.env("XDG_STATE_HOME", &state)
                    .env("SNAIL_USAGE_LOG", "off");
            }
            _ => {}
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{mode}: {out:?}");
        let expected = match mode {
            "xdg" | "xdg-no-home" => Some(state.join("snail/usage.jsonl")),
            "home" | "empty-xdg" | "relative-xdg" => {
                Some(home.join(".local/state/snail/usage.jsonl"))
            }
            "override" => Some(explicit.clone()),
            _ => None,
        };
        for path in [
            state.join("snail/usage.jsonl"),
            home.join(".local/state/snail/usage.jsonl"),
            explicit,
        ] {
            assert_eq!(
                path.exists(),
                expected.as_ref() == Some(&path),
                "{mode}: {}",
                path.display()
            );
            if path.exists() {
                let record: Value =
                    serde_json::from_str(fs::read_to_string(path).unwrap().trim()).unwrap();
                assert_eq!(record["tool_version"], env!("CARGO_PKG_VERSION"));
                assert_eq!(record["exit_code"], 3);
            }
        }
        assert!(!dir.join("relative-state").exists());
    }
}
