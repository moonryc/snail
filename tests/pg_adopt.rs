//! Explicit adoption uses only caller-provided disposable fixture servers.
use postgres::{Client, NoTls};
use serde_json::json;
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn adopt(url: &str, name: &str) -> Output {
    let w = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            w.path().to_str().unwrap(),
            "--pg-url",
            url,
            "pg-template",
            "--adopt",
            name,
        ])
        .output()
        .unwrap();
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(!w.path().join("report.json").exists());
    out
}
fn refused(out: Output, text: &str) {
    assert_eq!(out.status.code(), Some(6), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(text),
        "{out:?}"
    );
}
#[test]
fn adopt_flag_is_a_complete_alternative_to_dump_import() {
    refused(
        adopt("postgres://127.0.0.1:1/postgres", "snail_tpl_example"),
        "connection",
    );
    let w = tempfile::tempdir().unwrap();
    for extra in [
        vec!["--template", "snail_tpl_example"],
        vec!["--from", "fixture.sql"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_snail"))
            .args([
                "--workdir",
                w.path().to_str().unwrap(),
                "pg-template",
                "--adopt",
                "snail_tpl_example",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty());
    }
}
struct Resources {
    url: String,
    databases: Vec<String>,
    roles: Vec<String>,
}
impl Resources {
    fn new(url: &str) -> Self {
        Self {
            url: url.into(),
            databases: vec![],
            roles: vec![],
        }
    }
    fn database(&mut self, admin: &mut Client, name: &str) {
        assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        admin
            .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .unwrap();
        self.databases.push(name.into());
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        if let Ok(mut a) = Client::connect(&self.url, NoTls) {
            for name in &self.databases {
                let _ = a.batch_execute(&format!("DROP DATABASE IF EXISTS {name}"));
            }
            for name in &self.roles {
                let _ = a.batch_execute(&format!("DROP ROLE IF EXISTS {name}"));
            }
        }
    }
}
fn marker(admin: &mut Client, name: &str) -> Option<String> {
    admin
        .query_one(
            "SELECT shobj_description(oid,'pg_database') FROM pg_database WHERE datname=$1",
            &[&name],
        )
        .unwrap()
        .get(0)
}
#[test]
fn adoption_preserves_identity_data_connections_and_unrelated_databases() {
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP adoption contract: disposable server URL unset");
        return;
    };
    let mut a = Client::connect(&url, NoTls).unwrap();
    let mut cleanup = Resources::new(&url);
    let name = format!("archive_fixture_{}", std::process::id());
    cleanup.database(&mut a, &name);
    let mut cfg: postgres::Config = url.parse().unwrap();
    cfg.dbname(&name);
    let mut connected = cfg.connect(NoTls).unwrap();
    connected.batch_execute("CREATE TABLE adopt_data(n integer) WITH(autovacuum_enabled=false); INSERT INTO adopt_data VALUES(1)").unwrap();
    let pid: i32 = connected
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    refused(adopt(&url, &name), "open connections");
    assert_eq!(
        connected
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get::<_, i32>(0),
        pid
    );
    assert_eq!(marker(&mut a, &name), None);
    drop(connected);
    let row=a.query_one("SELECT oid::text, datallowconn, datistemplate, datconnlimit FROM pg_database WHERE datname=$1",&[&name]).unwrap();
    let before = (
        row.get::<_, String>(0),
        row.get::<_, bool>(1),
        row.get::<_, bool>(2),
        row.get::<_, i32>(3),
    );
    let role = format!("adopt_other_{}", std::process::id());
    a.batch_execute(&format!("CREATE ROLE {role} NOLOGIN"))
        .unwrap();
    cleanup.roles.push(role.clone());
    let foreign = format!("snail_tpl_foreign_{}", std::process::id());
    cleanup.database(&mut a, &foreign);
    a.batch_execute(&format!("ALTER DATABASE {foreign} OWNER TO {role}"))
        .unwrap();
    refused(adopt(&url, &foreign), "not owned by the connected role");
    assert_eq!(marker(&mut a, &foreign), None);
    // Run as an effective dedicated non-superuser role, not merely a superuser
    // whose ownership happens to match. The test login delegates SET ROLE.
    let as_role = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        format!(
            "{url}{}options=-c%20role%3D{role}",
            if url.contains('?') { "&" } else { "?" }
        )
    } else {
        format!("{url} options='-c role={role}'")
    };
    refused(adopt(&as_role, &foreign), "requires CREATEDB");
    a.batch_execute(&format!("ALTER ROLE {role} CREATEDB"))
        .unwrap();
    let out = adopt(&as_role, &foreign);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        marker(&mut a, &foreign).as_deref(),
        Some("snail tool-only template v1")
    );
    // Adoption must not invoke the stale-scratch sweep on unrelated databases.
    let stale = format!("snail_run_{}_1000000000", std::process::id());
    cleanup.database(&mut a, &stale);
    let out = adopt(&url, &name);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        marker(&mut a, &name).as_deref(),
        Some("snail tool-only template v1")
    );
    let row=a.query_one("SELECT oid::text, datallowconn, datistemplate, datconnlimit FROM pg_database WHERE datname=$1",&[&name]).unwrap();
    assert_eq!(
        before,
        (
            row.get::<_, String>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2),
            row.get::<_, i32>(3)
        )
    );
    assert!(
        a.query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname=$1)",
            &[&stale]
        )
        .unwrap()
        .get::<_, bool>(0)
    );
    refused(
        adopt(&url, &format!("snail_tpl_missing_{}", std::process::id())),
        "does not exist on the --pg-url server",
    );
    let out = adopt(&url, &name);
    assert!(out.status.success(), "{out:?}");
    let n: i32 = cfg
        .connect(NoTls)
        .unwrap()
        .query_one("SELECT n FROM adopt_data", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 1);
    let row=cfg.connect(NoTls).unwrap().query_one("SELECT ('epoch'::timestamptz AT TIME ZONE 'UTC')::text, 'infinity'::date::text, '-infinity'::timestamp::text, 'allballs'::time::text",&[]).unwrap();
    assert_eq!(
        (
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3)
        ),
        (
            "1970-01-01 00:00:00".into(),
            "infinity".into(),
            "-infinity".into(),
            "00:00:00".into()
        )
    );
    // The adopted non-prefix name must also be a usable manifest reference.
    let m = json!({"version":1,"language":"sql","original":{"code":"SELECT n FROM adopt_data WHERE n>=least(greatest($1,0),1)"},"candidates":[],"inputs":{"cases":[{"args":[1]}]},"postgres":{"template":name,"parameters":[{"type":"int"}],"scales":[{"size":1,"args":[1],"jitter":[1]},{"size":2,"args":[1],"jitter":[1]},{"size":3,"args":[1],"jitter":[1]}]}});
    let w = tempfile::tempdir().unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--workdir", w.path().to_str().unwrap(), "--pg-url", &url])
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
    assert!(out.status.success(), "{out:?}");
}
#[test]
fn adoption_never_discovers_a_database_on_another_server() {
    let (Ok(url), Ok(other)) = (
        std::env::var("SNAIL_TEST_PG_URL"),
        std::env::var("SNAIL_TEST_PG_OTHER_URL"),
    ) else {
        eprintln!("SKIP two-server adoption contract: two disposable URLs required");
        return;
    };
    let mut remote = Client::connect(&other, NoTls).unwrap();
    let mut cleanup = Resources::new(&other);
    let name = format!("snail_tpl_remote_{}", std::process::id());
    cleanup.database(&mut remote, &name);
    refused(adopt(&url, &name), "does not exist on the --pg-url server");
    assert_eq!(marker(&mut remote, &name), None);
}

fn restricted_database_is_unchanged(suffix: &str, setting: &str, reason: &str) {
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP adoption restriction contract: disposable server URL unset");
        return;
    };
    let mut a = Client::connect(&url, NoTls).unwrap();
    let mut cleanup = Resources::new(&url);
    let name = format!("adopt_{suffix}_{}", std::process::id());
    cleanup.database(&mut a, &name);
    a.batch_execute(&setting.replace("$DATABASE", &name))
        .unwrap();
    let state = |a: &mut Client| {
        let row=a.query_one("SELECT oid::text, datistemplate, datallowconn, pg_catalog.shobj_description(oid,'pg_database') FROM pg_catalog.pg_database WHERE datname=$1",&[&name]).unwrap();
        (
            row.get::<_, String>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2),
            row.get::<_, Option<String>>(3),
        )
    };
    let before = state(&mut a);
    let out = adopt(&url, &name);
    let after = state(&mut a);
    // Restore fixture flags before assertions so cleanup also works on failure.
    a.batch_execute(&format!(
        "ALTER DATABASE {name} IS_TEMPLATE false ALLOW_CONNECTIONS true"
    ))
    .unwrap();
    refused(out, reason);
    assert_eq!(after, before);
}
#[test]
fn adoption_refuses_a_postgresql_template_without_changes() {
    restricted_database_is_unchanged(
        "template",
        "ALTER DATABASE $DATABASE IS_TEMPLATE true",
        "datistemplate=true",
    );
}
#[test]
fn adoption_refuses_disabled_connections_without_changes() {
    restricted_database_is_unchanged(
        "disabled",
        "ALTER DATABASE $DATABASE ALLOW_CONNECTIONS false",
        "datallowconn=false",
    );
}
#[test]
fn adoption_refuses_an_existing_description_without_changes() {
    restricted_database_is_unchanged(
        "described",
        "COMMENT ON DATABASE $DATABASE IS 'existing fixture description'",
        "existing comment",
    );
}
