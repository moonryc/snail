//! Database-scoped statistics, using the same owned scratch lifecycle as SQL.
use super::*;
use crate::query_count::{Counts, StatementCount};

pub const PRELOAD_REQUIRED: &str = "pg_stat_statements must be loaded; start PostgreSQL with -c shared_preload_libraries=pg_stat_statements";

pub fn statements_loaded(url: &str, allow_remote_plaintext: bool) -> Result<bool, Error> {
    let c = config_with_options(
        url,
        RunOptions {
            allow_remote_plaintext,
            progress: false,
        },
    )?;
    let mut client = c
        .connect(NoTls)
        .map_err(|_| runtime("PostgreSQL connection failed"))?;
    client
        .batch_execute("SET statement_timeout='1s'")
        .map_err(|_| runtime("PostgreSQL setup failed"))?;
    loaded(&mut client)
}
fn loaded(client: &mut Client) -> Result<bool, Error> {
    // The shared_preload_libraries value itself is hidden from ordinary roles.
    // The extension registers this GUC in every backend when preloaded; checking
    // for it works without granting doctor pg_read_all_settings privileges.
    let present: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_settings WHERE name='pg_stat_statements.track')",
            &[],
        )
        .map_err(|_| runtime("cannot inspect pg_stat_statements preload"))?
        .get(0);
    Ok(present)
}

pub(crate) struct CountDatabase {
    monitor: Option<Client>,
    scratch: Scratch,
    dbid: u32,
    statistics_epoch: (i64, String),
    pub url: String,
    pub port: u16,
}
impl CountDatabase {
    pub fn check_server(url: &str, template: &str, options: RunOptions) -> Result<(), Error> {
        Self::checked_config(url, template, options).map(|_| ())
    }
    fn checked_config(
        url: &str,
        template: &str,
        options: RunOptions,
    ) -> Result<(Config, String), Error> {
        template_reference_name(template)?;
        let config = config_with_options(url, options)?;
        // Unlike ordinary SQL evaluation, trusted tests need a single, literal TCP
        // endpoint so the generated URL and Seatbelt grant describe the same server.
        let host = match config.get_hosts() {
            [postgres::config::Host::Tcp(h)]
                if ["localhost", "127.0.0.1", "::1"].contains(&h.as_str()) =>
            {
                h.clone()
            }
            _ => {
                return Err(Error::new(
                    ExitCode::Unsupported,
                    "query_count requires one local TCP PostgreSQL host",
                ));
            }
        };
        if !config.get_hostaddrs().is_empty()
            || config.get_ports().len() > 1
            || config.get_options().is_some()
            || config.get_user().is_none()
        {
            return Err(Error::new(
                ExitCode::Unsupported,
                "query_count requires a simple local PostgreSQL URL with an explicit user",
            ));
        }
        install_interrupts()?;
        let mut admin = admin(&config, template)?;
        if !loaded(&mut admin)? {
            return Err(runtime(PRELOAD_REQUIRED));
        }
        disposable_server(&mut admin)?;
        drop(admin);
        Ok((config, host))
    }
    pub fn create(url: &str, template: &str, options: RunOptions) -> Result<Self, Error> {
        let (config, host) = Self::checked_config(url, template, options)?;
        let scratch = Scratch::create(config, template, None)?;
        let port = scratch.config.get_ports().first().copied().unwrap_or(5432);
        let mut result = Self {
            monitor: None,
            scratch,
            dbid: 0,
            statistics_epoch: (0, String::new()),
            url: String::new(),
            port,
        };
        if let Err(error) = result.configure(&host) {
            // Cleanup failure has precedence over the setup failure, as in SQL.
            result.cleanup()?;
            return Err(error);
        }
        Ok(result)
    }
    fn configure(&mut self, host: &str) -> Result<(), Error> {
        self.monitor = Some(
            self.scratch
                .config
                .connect(NoTls)
                .map_err(|_| runtime("cannot connect to query-count clone"))?,
        );
        let monitor = self.monitor.as_mut().unwrap();
        // Only the monitor disables its own statistics. Test sessions inherit the
        // server's normal tracking. No query-text subtraction or global reset.
        let track: String = monitor
            .query_one("SHOW pg_stat_statements.track", &[])
            .map_err(|_| runtime(PRELOAD_REQUIRED))?
            .get(0);
        if track == "none" {
            return Err(runtime(
                "pg_stat_statements.track must not be none for test sessions",
            ));
        }
        monitor.batch_execute("SET statement_timeout='2s'; SET pg_stat_statements.track='none'; CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
            .map_err(|_| runtime("query_count needs permission to CREATE EXTENSION, SET pg_stat_statements.track, read statistics and execute database-scoped reset"))?;
        self.dbid = monitor
            .query_opt(
                "SELECT oid FROM pg_database WHERE datname=current_database()",
                &[],
            )
            .map_err(|_| {
                Error::new(
                    ExitCode::Unsupported,
                    "the clone's dbid can't be determined",
                )
            })?
            .ok_or_else(|| {
                Error::new(
                    ExitCode::Unsupported,
                    "the clone's dbid can't be determined",
                )
            })?
            .get(0);
        let host = if host == "::1" { "[::1]" } else { host };
        let user = encode(self.scratch.config.get_user().unwrap());
        let password = self
            .scratch
            .config
            .get_password()
            .map(|p| format!(":{}", encode_bytes(p)))
            .unwrap_or_default();
        self.url = format!(
            "postgresql://{user}{password}@{host}:{}/{}?connect_timeout=2",
            self.port, self.scratch.name
        );
        self.reset()
    }
    pub fn reset(&mut self) -> Result<(), Error> {
        let monitor = self.monitor.as_mut().unwrap();
        // Both the old three-argument and newer four-argument (defaulted last
        // argument) signatures support this call. Never fall back to global reset.
        monitor.query_one("SELECT pg_stat_statements_reset(0::oid,$1::oid,0::bigint)", &[&self.dbid])
            .map_err(|_| Error::new(ExitCode::Unsupported, "database-scoped pg_stat_statements_reset unavailable or denied; global reset and parallel fallback refused"))?;
        self.statistics_epoch = epoch(monitor)?;
        Ok(())
    }
    pub fn counts(&mut self) -> Result<Counts, Error> {
        let monitor = self.monitor.as_mut().unwrap();
        let sessions: i64 = monitor
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datid=$1 AND pid<>pg_backend_pid()",
                &[&self.dbid],
            )
            .map_err(|_| runtime("cannot inspect test database sessions"))?
            .get(0);
        if sessions != 0 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "test left database sessions open; query count incomplete",
            ));
        }
        if epoch(monitor)? != self.statistics_epoch {
            return Err(Error::new(
                ExitCode::Unsupported,
                "pg_stat_statements entries were evicted or globally reset; query count incomplete",
            ));
        }
        let rows = monitor.query("SELECT query, calls, rows FROM pg_stat_statements WHERE dbid=$1 ORDER BY calls DESC, queryid, userid, toplevel", &[&self.dbid])
            .map_err(|_| runtime("cannot read clone query-count statistics"))?;
        if epoch(monitor)? != self.statistics_epoch {
            return Err(Error::new(
                ExitCode::Unsupported,
                "pg_stat_statements entries were evicted or globally reset; query count incomplete",
            ));
        }
        let mut counts = Counts {
            calls: 0,
            rows: 0,
            distinct_statements: rows.len(),
            top_statements: Vec::new(),
        };
        for row in rows {
            let text: String = row.try_get(0).map_err(|_| {
                runtime("normalized statement text unavailable; grant statistics read permission")
            })?;
            let calls: i64 = row.get(1);
            let affected: i64 = row.get(2);
            counts.calls += calls as u64;
            counts.rows += affected as u64;
            if counts.top_statements.len() < 5 {
                counts.top_statements.push(StatementCount {
                    statement: text,
                    calls: calls as u64,
                    rows: affected as u64,
                });
            }
        }
        Ok(counts)
    }
    pub fn cleanup(mut self) -> Result<(), Error> {
        drop(self.monitor.take());
        self.scratch.cleanup()
    }
}
fn tool_clone(name: &str) -> bool {
    let Some(tail) = name
        .strip_prefix("snail_run_")
        .or_else(|| name.strip_prefix("codeopt_run_"))
    else {
        return false;
    };
    let Some((pid, stamp)) = tail.split_once('_') else {
        return false;
    };
    identifier(name)
        && !pid.is_empty()
        && !stamp.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && pid.parse::<u32>().is_ok()
        && stamp.parse::<u128>().is_ok()
}
fn disposable_server(admin: &mut Client) -> Result<(), Error> {
    let rows=admin.query("SELECT datname,datdba=current_user::regrole,shobj_description(oid,'pg_database') FROM pg_database WHERE datname NOT IN ('postgres','template0','template1')",&[])
        .map_err(|_|runtime("cannot inspect disposable server databases"))?;
    let other = rows
        .iter()
        .filter(|row| {
            let name: String = row.get(0);
            let owned: bool = row.get(1);
            let marker: Option<String> = row.get(2);
            !(owned
                && (tool_clone(&name)
                    || (marker.as_deref() == Some(MARKER)
                        && template_reference_name(&name).is_ok())))
        })
        .count();
    if other != 0 {
        return Err(runtime(format!(
            "not a disposable server: {other} other databases"
        )));
    }
    Ok(())
}
fn epoch(monitor: &mut Client) -> Result<(i64, String), Error> {
    let row = monitor
        .query_one(
            "SELECT dealloc, stats_reset::text FROM pg_stat_statements_info",
            &[],
        )
        .map_err(|_| {
            runtime("pg_stat_statements_info unavailable; cannot detect incomplete counts")
        })?;
    Ok((row.get(0), row.get(1)))
}
// Fields drop in declaration order: close the monitor before Scratch's retry.
fn encode(value: &str) -> String {
    encode_bytes(value.as_bytes())
}
fn encode_bytes(value: &[u8]) -> String {
    value
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(b) {
                (*b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
