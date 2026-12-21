//! Role-scoped statistics, using the same owned scratch lifecycle as SQL.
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
    role: Option<RunRole>,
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
        let role_config = config.clone();
        let mut scratch = {
            let _publication = PublicationGuard::acquire(&role_config)?;
            let mut scratch = Scratch::create(config, template, None)?;
            scratch
                .admin
                .batch_execute(&format!(
                    "REVOKE CONNECT ON DATABASE {} FROM PUBLIC",
                    quote(&scratch.name)
                ))
                .map_err(|_| runtime("cannot restrict clone CONNECT privileges"))?;
            scratch
        };
        sweep_run_roles(&mut scratch.admin)?;
        let port = scratch.config.get_ports().first().copied().unwrap_or(5432);
        let mut result = Self {
            monitor: None,
            scratch,
            role: None,
            dbid: 0,
            statistics_epoch: (0, String::new()),
            url: String::new(),
            port,
        };
        if let Err(error) = result.configure(&host, &role_config) {
            // Cleanup failure has precedence over the setup failure, as in SQL.
            result.cleanup()?;
            return Err(error);
        }
        if options.progress {
            eprintln!("snail: query-count clone ready: {}", result.scratch.name);
        }
        Ok(result)
    }
    fn configure(&mut self, host: &str, role_config: &Config) -> Result<(), Error> {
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
        self.role = Some(RunRole::create(role_config)?);
        let role = self.role.as_mut().unwrap();
        monitor
            .batch_execute(&format!(
                "GRANT CONNECT ON DATABASE {} TO {}",
                quote(&self.scratch.name),
                quote(&role.name)
            ))
            .map_err(|_| runtime("cannot restrict clone CONNECT privileges"))?;
        let schemas=monitor.query("SELECT nspname FROM pg_namespace WHERE nspname NOT LIKE 'pg_%' AND nspname<>'information_schema'",&[])
            .map_err(|_|runtime("cannot inspect clone schemas"))?;
        for row in schemas {
            let schema: String = row.get(0);
            monitor.batch_execute(&format!("GRANT USAGE,CREATE ON SCHEMA {} TO {}; GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA {} TO {}; GRANT USAGE,SELECT,UPDATE ON ALL SEQUENCES IN SCHEMA {} TO {}",quote(&schema),quote(&role.name),quote(&schema),quote(&role.name),quote(&schema),quote(&role.name)))
                .map_err(|_|runtime("cannot grant clone-local test privileges"))?;
        }
        let reset_rights:bool=monitor.query_one("SELECT EXISTS(SELECT 1 FROM pg_proc WHERE proname='pg_stat_statements_reset' AND has_function_privilege($1::oid,oid,'EXECUTE'))",&[&role.id])
            .map_err(|_|runtime("cannot inspect test-role statistics-reset permissions"))?.get(0);
        if reset_rights {
            return Err(runtime(
                "run role can execute pg_stat_statements_reset; query count not trustworthy",
            ));
        }
        role.check_connect(self.dbid)?;
        self.url = format!(
            "postgresql://{}:{}@{host}:{}/{}?connect_timeout=2",
            encode(&role.name),
            role.password,
            self.port,
            self.scratch.name
        );
        disposable_server(&mut self.scratch.admin)?;
        self.reset()
    }
    pub fn reset(&mut self) -> Result<(), Error> {
        let monitor = self.monitor.as_mut().unwrap();
        // Both the old three-argument and newer four-argument (defaulted last
        // argument) signatures support this call. Never fall back to global reset.
        monitor.query_one("SELECT pg_stat_statements_reset($1::oid,0::oid,0::bigint)", &[&self.role.as_ref().unwrap().id])
            .map_err(|_| Error::new(ExitCode::Unsupported, "role-scoped pg_stat_statements_reset unavailable or denied; global reset refused"))?;
        self.statistics_epoch = epoch(monitor)?;
        Ok(())
    }
    pub fn counts(&mut self) -> Result<Counts, Error> {
        let monitor_pid: i32 = self
            .monitor
            .as_mut()
            .unwrap()
            .query_one("SELECT pg_backend_pid()", &[])
            .map_err(|_| runtime("cannot identify monitoring session"))?
            .get(0);
        let sessions: i64 = self
            .scratch
            .admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datid=$1 AND pid<>$2",
                &[&self.dbid, &monitor_pid],
            )
            .map_err(|_| runtime("cannot inspect test database sessions"))?
            .get(0);
        if sessions != 0 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "test left database sessions open; query count incomplete",
            ));
        }
        let monitor = self.monitor.as_mut().unwrap();
        if epoch(monitor)? != self.statistics_epoch {
            return Err(Error::new(
                ExitCode::Unsupported,
                "query count not trustworthy",
            ));
        }
        let rows = statement_rows(monitor, self.role.as_ref().unwrap().id)?;
        if epoch(monitor)? != self.statistics_epoch {
            return Err(Error::new(
                ExitCode::Unsupported,
                "query count not trustworthy",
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
        self.scratch.cleanup()?;
        if let Some(role) = self.role.as_mut() {
            role.cleanup()?;
        }
        Ok(())
    }
}
fn statement_rows(monitor: &mut Client, role: u32) -> Result<Vec<postgres::Row>, Error> {
    monitor.query("SELECT query,calls,rows FROM pg_stat_statements WHERE userid=$1 ORDER BY calls DESC,queryid,dbid,toplevel",&[&role])
        .map_err(|_|runtime("cannot read role-wide query-count statistics"))
}
// Advisory locks are database-local, so every caller uses postgres regardless of
// the URL's maintenance database. Never hold this lock while the test executes.
const PUBLICATION_LOCK: i64 = 0x736e61696c716370;
struct PublicationGuard {
    session: Client,
}
impl PublicationGuard {
    fn acquire(config: &Config) -> Result<Self, Error> {
        let mut config = config.clone();
        config.dbname("postgres");
        let mut session = config
            .connect(NoTls)
            .map_err(|_| runtime("cannot connect for clone-publication coordination"))?;
        session
            .batch_execute("SET statement_timeout='10s'; SET lock_timeout='0'")
            .map_err(|_| runtime("cannot configure clone-publication coordination"))?;
        session
            .query_one("SELECT pg_advisory_lock($1)", &[&PUBLICATION_LOCK])
            .map_err(|_| runtime("clone-publication lock unavailable or timed out"))?;
        Ok(Self { session })
    }
}
impl Drop for PublicationGuard {
    fn drop(&mut self) {
        let _ = self
            .session
            .query_one("SELECT pg_advisory_unlock($1)", &[&PUBLICATION_LOCK]);
    }
}

fn role_create_statement(name: &str, password: &str) -> String {
    let verifier = postgres_protocol::password::scram_sha_256(password.as_bytes());
    format!(
        "CREATE ROLE {} LOGIN PASSWORD '{}' NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS NOINHERIT",
        quote(name),
        verifier
    )
}
const ROLE_MARKER: &str = "snail query-count role v1";
struct RunRole {
    admin: Client,
    config: Config,
    name: String,
    id: u32,
    password: String,
    cleaned: bool,
}
impl RunRole {
    fn create(config: &Config) -> Result<Self, Error> {
        use std::io::Read;
        let mut bytes = [0u8; 48];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|_| runtime("operating-system randomness unavailable for test credentials"))?;
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| runtime("role clock unavailable"))?
            .as_nanos();
        let name = format!(
            "snail_qc_{}_{stamp}_{}",
            std::process::id(),
            hex(&bytes[..8])
        );
        let password = hex(&bytes[16..]);
        let mut admin = config
            .connect(NoTls)
            .map_err(|_| runtime("cannot connect for test-role administration"))?;
        admin
            .batch_execute("SET statement_timeout='2s'; SET lock_timeout='500ms'")
            .map_err(|_| runtime("cannot configure test-role administration"))?;
        let identity = admin
            .query_one(
                "SELECT current_user::regrole::oid,current_setting('server_version_num')::integer",
                &[],
            )
            .map_err(|_| runtime("cannot identify test-role administrator"))?;
        let owner: u32 = identity.get(0);
        let version: i32 = identity.get(1);
        let can_hide_utility: bool = if version >= 150000 {
            admin.query_one("SELECT has_parameter_privilege(current_user,'pg_stat_statements.track_utility','SET')",&[])
                .map_err(|_|runtime("cannot inspect role-administration tracking privileges"))?.get(0)
        } else {
            admin
                .query_one("SELECT rolsuper FROM pg_roles WHERE oid=$1", &[&owner])
                .map_err(|_| runtime("cannot inspect role-administration tracking privileges"))?
                .get(0)
        };
        // Established client-side SCRAM formatting: no plaintext password enters
        // a SQL command, even when statement/error logging cannot be disabled.
        let role_statement = role_create_statement(&name, &password);
        let mut transaction = admin
            .transaction()
            .map_err(|_| runtime("cannot begin test-role creation"))?;
        if can_hide_utility {
            transaction
                .batch_execute("SET LOCAL pg_stat_statements.track_utility=off")
                .map_err(|_| runtime("cannot suppress role-administration utility tracking"))?;
        }
        transaction.batch_execute(&role_statement).map_err(|_| {
            runtime("cannot create restricted query-count LOGIN role; CREATEROLE is required")
        })?;
        // Mark in the same transaction so a hard interruption cannot publish an
        // unmarked role that the conservative stale sweep would have to retain.
        transaction
            .batch_execute(&format!(
                "COMMENT ON ROLE {} IS '{ROLE_MARKER} owner {owner}'",
                quote(&name)
            ))
            .map_err(|_| runtime("cannot mark query-count role for cleanup"))?;
        transaction
            .commit()
            .map_err(|_| runtime("cannot commit test-role creation"))?;
        let mut role = Self {
            admin,
            config: config.clone(),
            name,
            id: 0,
            password,
            cleaned: false,
        };
        role.id = role
            .admin
            .query_one("SELECT oid FROM pg_roles WHERE rolname=$1", &[&role.name])
            .map_err(|_| runtime("cannot determine test-role identity"))?
            .get(0);
        let monitor_membership:bool=role.admin.query_one("SELECT pg_has_role($1,'pg_monitor','MEMBER') OR pg_has_role($1,'pg_read_all_stats','MEMBER') OR pg_has_role($1,current_user,'MEMBER')",&[&role.name])
            .map_err(|_|runtime("cannot inspect test-role memberships"))?.get(0);
        if monitor_membership {
            return Err(runtime(
                "run role has monitoring privileges; query count not trustworthy",
            ));
        }
        let unsafe_parameter = if version >= 150000 {
            role.admin
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM pg_settings WHERE name IN ('pg_stat_statements.track','pg_stat_statements.track_utility','pg_stat_statements.track_planning') AND has_parameter_privilege($1,name,'SET'))",
                    &[&role.name],
                )
                .map_err(|_| runtime("cannot inspect statistics parameter privileges"))?
                .get::<_, bool>(0)
        } else {
            role.admin.query_one("SELECT context<>'superuser' FROM pg_settings WHERE name='pg_stat_statements.track'",&[])
                .map_err(|_|runtime("cannot inspect statistics parameter context"))?.get::<_,bool>(0)
        };
        if unsafe_parameter {
            return Err(runtime(
                "run role can change pg_stat_statements.track; query count not trustworthy",
            ));
        }
        Ok(role)
    }
    fn check_connect(&mut self, clone: u32) -> Result<(), Error> {
        let _publication = PublicationGuard::acquire(&self.config)?;
        let other:bool=self.admin.query_one("SELECT EXISTS(SELECT 1 FROM pg_database WHERE oid<>$2 AND has_database_privilege($1,oid,'CONNECT'))",&[&self.name,&clone])
            .map_err(|_|runtime("cannot inspect test-role CONNECT privileges"))?.get(0);
        if other {
            return Err(runtime(
                "run role has CONNECT on another database; provision a disposable server with restricted CONNECT grants",
            ));
        }
        Ok(())
    }
    fn cleanup(&mut self) -> Result<(), Error> {
        if !self.cleaned {
            self.admin.batch_execute(&format!("DROP ROLE {}",quote(&self.name)))
            .map_err(|_|runtime("query-count role cleanup failed; remove the restricted role after resolving dependencies"))?;
            self.cleaned = true;
        }
        Ok(())
    }
}
impl Drop for RunRole {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
fn sweep_run_roles(admin: &mut Client) -> Result<(), Error> {
    let owner: u32 = admin
        .query_one("SELECT current_user::regrole::oid", &[])
        .map_err(|_| runtime("cannot identify stale-role administrator"))?
        .get(0);
    let marker = format!("{ROLE_MARKER} owner {owner}");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| runtime("stale-role clock unavailable"))?
        .as_nanos();
    let rows=admin.query("SELECT rolname FROM pg_roles r WHERE shobj_description(oid,'pg_authid')=$1 AND NOT rolsuper AND NOT rolcreatedb AND NOT rolcreaterole AND NOT rolreplication AND NOT rolbypassrls AND NOT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.usesysid=r.oid)",&[&marker])
        .map_err(|_|runtime("cannot inspect stale query-count roles"))?;
    for row in rows {
        let name: String = row.get(0);
        let Some(tail) = name.strip_prefix("snail_qc_") else {
            continue;
        };
        let parts: Vec<_> = tail.split('_').collect();
        if parts.len() != 3
            || parts[0].parse::<u32>().is_err()
            || parts[2].len() != 16
            || !parts[2].bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        if parts[1]
            .parse::<u128>()
            .ok()
            .and_then(|stamp| now.checked_sub(stamp))
            .is_some_and(|age| age > 3_600_000_000_000)
        {
            check_interrupted()?;
            admin
                .batch_execute(&format!("DROP ROLE {}", quote(&name)))
                .map_err(|_| runtime("stale query-count role cleanup blocked by dependencies"))?;
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn role_statement_contains_a_scram_verifier_not_the_plain_password() {
        let password = "fixture-password-only";
        let statement = role_create_statement("fixture_role", password);
        assert!(statement.contains("PASSWORD 'SCRAM-SHA-256$"));
        assert!(!statement.contains(password));
    }
    #[test]
    fn connect_checks_wait_for_clone_publication() {
        let _database_lock = super::super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
            return;
        };
        let config: Config = url.parse().unwrap();
        let mut admin = config.connect(NoTls).unwrap();
        let mut role = RunRole::create(&config).unwrap();
        let first = format!("publication_first_{}", std::process::id());
        let second = format!("publication_second_{}", std::process::id());
        admin
            .batch_execute(&format!("CREATE DATABASE {first}"))
            .unwrap();
        admin.batch_execute(&format!("REVOKE CONNECT ON DATABASE {first} FROM PUBLIC; GRANT CONNECT ON DATABASE {first} TO {}",quote(&role.name))).unwrap();
        let id: u32 = admin
            .query_one("SELECT oid FROM pg_database WHERE datname=$1", &[&first])
            .unwrap()
            .get(0);
        // Model a publisher while its new clone still has default PUBLIC CONNECT.
        let key: i64 = 0x736e61696c716370;
        admin
            .query_one("SELECT pg_advisory_lock($1)", &[&key])
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {second}"))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = role.check_connect(id);
            tx.send(()).unwrap();
            (role, result)
        });
        let crossed_barrier = rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_ok();
        admin
            .batch_execute(&format!("REVOKE CONNECT ON DATABASE {second} FROM PUBLIC"))
            .unwrap();
        admin
            .query_one("SELECT pg_advisory_unlock($1)", &[&key])
            .unwrap();
        let (mut role, result) = worker.join().unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE {first}"))
            .unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE {second}"))
            .unwrap();
        role.cleanup().unwrap();
        assert!(
            !crossed_barrier,
            "CONNECT check crossed an unfinished clone-publication barrier"
        );
        assert!(result.is_ok(), "{result:?}");
    }
    #[test]
    fn role_administration_never_records_the_plain_password() {
        let _database_lock = super::super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
            return;
        };
        let config: Config = url.parse().unwrap();
        let mut admin = config.connect(NoTls).unwrap();
        admin
            .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
            .unwrap();
        let mut role = RunRole::create(&config).unwrap();
        let exposed: bool = admin
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_statements WHERE position($1 in query)>0)",
                &[&role.password],
            )
            .unwrap()
            .get(0);
        let stored: String = admin
            .query_one(
                "SELECT rolpassword FROM pg_authid WHERE rolname=$1",
                &[&role.name],
            )
            .unwrap()
            .get(0);
        role.cleanup().unwrap();
        assert!(stored.starts_with("SCRAM-SHA-256$"));
        assert!(
            !exposed,
            "role administration recorded a plaintext password"
        );
    }
    #[test]
    fn role_statistics_include_every_database_not_only_the_clone() {
        let _database_lock = super::super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP: explicit disposable SNAIL_TEST_PG_URL required");
            return;
        };
        let config: Config = url.parse().unwrap();
        let mut admin = config.connect(NoTls).unwrap();
        let first = format!("count_fixture_a_{}", std::process::id());
        let second = format!("count_fixture_b_{}", std::process::id());
        admin
            .batch_execute(&format!("CREATE DATABASE {first}"))
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {second}"))
            .unwrap();
        let mut role = RunRole::create(&config).unwrap();
        let role_id: u32 = admin
            .query_one("SELECT oid FROM pg_roles WHERE rolname=$1", &[&role.name])
            .unwrap()
            .get(0);
        admin
            .batch_execute(&format!(
                "GRANT CONNECT ON DATABASE {first},{second} TO {}",
                quote(&role.name)
            ))
            .unwrap();
        let mut cfg = config.clone();
        cfg.user(&role.name).password(&role.password).dbname(&first);
        let mut client = cfg.connect(NoTls).unwrap();
        client.query_one("SELECT 1", &[]).unwrap();
        drop(client);
        cfg.dbname(&second);
        let mut client = cfg.connect(NoTls).unwrap();
        for _ in 0..3 {
            client.query_one("SELECT 1", &[]).unwrap();
        }
        drop(client);
        cfg = config.clone();
        cfg.dbname(&first);
        let mut monitor = cfg.connect(NoTls).unwrap();
        monitor
            .batch_execute(
                "SET pg_stat_statements.track='none'; CREATE EXTENSION pg_stat_statements",
            )
            .unwrap();
        let calls: i64 = statement_rows(&mut monitor, role_id)
            .unwrap()
            .iter()
            .map(|r| r.get::<_, i64>(1))
            .sum();
        drop(monitor);
        admin
            .batch_execute(&format!("DROP DATABASE {first}"))
            .unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE {second}"))
            .unwrap();
        role.cleanup().unwrap();
        assert_eq!(
            calls, 4,
            "role-wide observations must count work in both databases"
        );
    }
}
