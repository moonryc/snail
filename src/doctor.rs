//! Local, bounded diagnostics. PostgreSQL is opt-in and checked in a killed-on-timeout child.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::error::{Error, ExitCode};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
pub struct Check {
    pub check: &'static str,
    pub status: &'static str,
    pub detail: String,
}
fn check(name: &'static str, ok: bool, detail: &'static str) -> Check {
    Check {
        check: name,
        status: if ok { "ok" } else { "failed" },
        detail: detail.into(),
    }
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn run(
    workdir: Option<&Path>,
    pg_url: Option<&str>,
    allow_remote: bool,
    json_output: bool,
    no_usage: bool,
) -> Result<(), Error> {
    run_with_repo(workdir, pg_url, allow_remote, json_output, no_usage, None)
}
pub fn run_with_repo(
    workdir: Option<&Path>,
    pg_url: Option<&str>,
    allow_remote: bool,
    json_output: bool,
    no_usage: bool,
    repo: Option<&Path>,
) -> Result<(), Error> {
    run_with_interpreter(
        workdir,
        pg_url,
        allow_remote,
        json_output,
        no_usage,
        repo,
        None,
    )
}

pub fn run_with_interpreter(
    workdir: Option<&Path>,
    pg_url: Option<&str>,
    allow_remote: bool,
    json_output: bool,
    no_usage: bool,
    repo: Option<&Path>,
    interpreter: Option<&Path>,
) -> Result<(), Error> {
    let temporary = if workdir.is_none() {
        let base = std::env::temp_dir();
        let path = (0..100)
            .map(|n| base.join(format!("snail-doctor-{}-{n}", std::process::id())))
            .find(|p| fs::create_dir(p).is_ok())
            .ok_or_else(|| Error::internal("cannot create doctor workdir", "allocation failed"))?;
        Some(Temporary(path))
    } else {
        None
    };
    let root = workdir.unwrap_or_else(|| &temporary.as_ref().unwrap().0);
    let workspace = crate::report::Workspace::create(root);
    let mut checks = Vec::new();
    if let Some(repo) = repo.filter(|_| interpreter.is_none()) {
        match crate::packages::declared(repo)
            .and_then(|names| crate::packages::presence(repo, &names))
        {
            Ok(missing) if missing.is_empty() => checks.push(check(
                "packages",
                true,
                "declared dependencies resolve (metadata only)",
            )),
            Ok(missing) => {
                for detail in missing {
                    checks.push(Check {
                        check: "packages",
                        status: "failed",
                        detail,
                    });
                }
            }
            Err(error) => checks.push(Check {
                check: "packages",
                status: "failed",
                detail: error.to_string(),
            }),
        }
    }

    let writable = workspace.as_ref().is_ok_and(|w| {
        let path = w
            .root()
            .join(format!(".doctor-write-{}", std::process::id()));
        let ok = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .and_then(|mut f| f.write_all(b"doctor"))
            .is_ok();
        if ok {
            let _ = fs::remove_file(path);
        }
        ok
    });
    checks.push(check(
        "workdir_write",
        writable,
        "temporary workdir write and cleanup",
    ));
    if let Some(interpreter) = interpreter {
        #[cfg(snail_python_native)]
        let result = crate::python::doctor::check(interpreter, root);
        #[cfg(not(snail_python_native))]
        let result: Result<(), Error> = {
            let _ = interpreter;
            Err(Error::new(
                ExitCode::RuntimeUnavailable,
                "this build has no native Python adapter",
            ))
        };

        checks.push(Check {
            check: "python_worker",
            status: if result.is_ok() { "ok" } else { "failed" },
            detail: result.err().map_or_else(
                || "selected Python worker startup and fixed control".into(),
                |error| error.to_string(),
            ),
        });
    } else {
        let node = crate::execution::find_node();
        let probe = workspace
            .as_ref()
            .ok()
            .and_then(|w| crate::execution::doctor_node(w.root()).ok());
        let node_ok = probe.as_ref().is_some_and(|v| {
            v["version"]
                .as_str()
                .and_then(|s| {
                    s.trim_start_matches('v')
                        .split('.')
                        .next()?
                        .parse::<u32>()
                        .ok()
                })
                .is_some_and(|n| n >= 24)
                && v["release"] == "node"
                && v["source"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("https://nodejs.org/"))
        });
        if let Err(error) = node {
            checks.push(Check {
                check: "node",
                status: "failed",
                detail: error.to_string(),
            });
            checks.push(Check {
                check: "sandbox",
                status: "skipped",
                detail: "node not found".into(),
            });
        } else {
            checks.push(check(
                "node",
                node_ok,
                "official Node 24+ compatible startup (no provenance attestation)",
            ));
            checks.push(check(
                "sandbox",
                probe
                    .as_ref()
                    .is_some_and(|v| v["permission"] == false && v["network_denied"] == true),
                "Seatbelt startup, filesystem permission and network denial",
            ));
        }
    }
    checks.push(check(
        "cache_permissions",
        workspace
            .as_ref()
            .is_ok_and(|w| permissions(&w.root().join("cache"), true)),
        "cache is writable, readable and not a symlink",
    ));
    if let Some(path) = crate::usage::path().filter(|_| !no_usage) {
        checks.push(check(
            "usage_permissions",
            permissions(&path, false),
            "private append journal or writable parent",
        ));
    } else {
        checks.push(Check {
            check: "usage_permissions",
            status: "skipped",
            detail: "usage log disabled".into(),
        });
    }
    if let Some(url) = pg_url {
        let probe = postgres_child(url, allow_remote);
        checks.push(check(
            "postgres_reach",
            probe.as_ref().is_some_and(|v| v["reachable"] == true),
            "explicit PostgreSQL connection (bounded, no database changes)",
        ));
        checks.push(check(
            "postgres_createdb",
            probe.as_ref().is_some_and(|v| v["createdb"] == true),
            "current role has CREATEDB or superuser right",
        ));
        checks.push(check(
            "pg_stat_statements",
            probe
                .as_ref()
                .is_some_and(|v| v["pg_stat_statements"] == true),
            "query_count requires -c shared_preload_libraries=pg_stat_statements",
        ));
    }
    if json_output {
        println!(
            "{}",
            serde_json::to_string(&checks).map_err(|e| Error::internal("doctor JSON", e))?
        );
    } else {
        for c in &checks {
            println!("{}: {} — {}", c.check, c.status, c.detail);
        }
    }
    if checks
        .iter()
        .any(|c| c.check == "python_worker" && c.status == "failed")
    {
        Err(Error::new(ExitCode::CheckFailed, "doctor check failed"))
    } else if checks
        .iter()
        .any(|c| c.check == "postgres_reach" && c.status == "ok")
        && checks
            .iter()
            .any(|c| c.check == "pg_stat_statements" && c.status == "failed")
    {
        Err(Error::new(
            ExitCode::RuntimeUnavailable,
            "pg_stat_statements must be loaded; start PostgreSQL with -c shared_preload_libraries=pg_stat_statements",
        ))
    } else if checks.iter().any(|c| c.status == "failed") {
        Err(Error::new(ExitCode::CheckFailed, "doctor check failed"))
    } else {
        Ok(())
    }
}

fn permissions(path: &Path, directory: bool) -> bool {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if m.file_type().is_symlink()
                || (directory && !m.is_dir())
                || (!directory && !m.is_file())
            {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = m.permissions().mode();
                if mode & 0o600 != 0o600
                    || (directory && mode & 0o100 == 0)
                    || (!directory && mode & 0o077 != 0)
                {
                    return false;
                }
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .is_some_and(|p| permissions(p, true)),
        Err(_) => false,
    }
}

fn postgres_child(url: &str, allow_remote: bool) -> Option<Value> {
    let mut c = Command::new(std::env::current_exe().ok()?);
    c.args(["--no-usage-log", "--pg-url", url]);
    if allow_remote {
        c.arg("--pg-allow-remote-plaintext");
    }
    c.arg("__doctor-pg")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = c.spawn().ok()?;
    let output = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        let result = output
            .take(64 * 1024)
            .read_to_end(&mut data)
            .ok()
            .and_then(|_| serde_json::from_slice(&data).ok());
        let _ = tx.send(result);
    });
    let value = rx.recv_timeout(Duration::from_secs(3)).ok().flatten();
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    value
}

pub fn postgres_probe(url: &str, allow_remote: bool) -> Value {
    let result = crate::sql::doctor_postgres(url, allow_remote);
    match result {
        Ok(createdb) => json!({"reachable":true,"createdb":createdb,
            "pg_stat_statements":crate::sql::statements_loaded(url, allow_remote).unwrap_or(false)}),
        Err(_) => json!({"reachable":false,"createdb":false}),
    }
}
