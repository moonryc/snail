//! PostgreSQL evaluation. SQL is parsed before connection and an intentionally
//! narrow AST allowlist fails closed. The caller's server/template are trusted.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres::types::{Format, FromSql, IsNull, ToSql, Type, to_sql_checked};
use postgres::{Client, Config, NoTls, Statement as PgPrepared};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlparser::ast::{self, Expr, ObjectName, SetExpr, Statement, TableFactor, Visit, Visitor};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::Mode;
use crate::error::{Error, ExitCode};
use crate::manifest::{Inputs, ParsedManifest};
use crate::report::{Measurements, Report};
use crate::selection::{self, Evaluation, Timing};

mod query_count_db;

#[cfg(test)]
fn database_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}
pub(crate) use query_count_db::CountDatabase;
pub use query_count_db::statements_loaded;

type SqlResult<T> = Result<T, String>;
const MARKER: &str = "snail tool-only template v1";
const MAX_ROWS: usize = 200_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresOptions {
    #[serde(skip)]
    pub(crate) active_workload: Option<Vec<Vec<Value>>>,
    pub template: String,
    #[serde(default)]
    pub writing: bool,
    pub parameters: Vec<ParameterType>,
    #[serde(default = "default_max_parameters")]
    pub max_parameters: usize,
    pub scales: Vec<Scale>,
    #[serde(default = "default_timeout")]
    pub statement_timeout_ms: u64,
}
fn default_max_parameters() -> usize {
    16
}
fn default_timeout() -> u64 {
    500
}

/// SQL extends the ordinary scalar/array type grammar, with explicit nullability.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ParameterType {
    Int {},
    Bigint {},
    Numeric {},
    Text {},
    Timestamptz {},
    Number {},
    String {},
    Boolean {},
    Date {},
    Array { items: Box<ParameterType> },
    Nullable { items: Box<ParameterType> },
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scale {
    pub size: u64,
    /// Base typed parameter values. Each batch gets independent deterministic jitter.
    pub args: Vec<Value>,
    /// Nonnegative integer jitter for numeric parameters (0 keeps a fixed value).
    pub jitter: Vec<u32>,
}
impl PostgresOptions {
    pub fn validate(&self, inputs: &Inputs) -> Result<(), Error> {
        template_reference_name(&self.template)?;
        if !(1..=2000).contains(&self.statement_timeout_ms)
            || !(1..=64).contains(&self.max_parameters)
            || self.parameters.len() > self.max_parameters
            || self.scales.len() != 3
            || self.scales.iter().any(|s| s.size == 0)
            || self.scales.windows(2).any(|w| w[0].size >= w[1].size)
            || inputs.cases.len() > 256
            || inputs.types.is_some()
            || inputs.generated_sizes.is_some()
        {
            return Err(Error::invalid(
                "SQL requires three increasing postgres.scales, parameters within max_parameters (default 16, hard max 64), <=256 cases, timeout 1..2000ms; inputs.types/generated_sizes are TS/JS-only",
            ));
        }
        for t in &self.parameters {
            t.pg_type(0).map_err(Error::invalid)?;
        }
        for s in &self.scales {
            if s.args.len() != self.parameters.len() || s.jitter.len() != s.args.len() {
                return Err(Error::invalid(
                    "each SQL scale needs one arg and jitter per parameter",
                ));
            }
            for ((t, v), j) in self.parameters.iter().zip(&s.args).zip(&s.jitter) {
                t.encode(v).map_err(Error::invalid)?;
                if *j > 1_000_000 {
                    return Err(Error::invalid("SQL jitter must be <=1000000"));
                }
                if *j > 0 {
                    t.jitter(v, *j as i64).map_err(Error::invalid)?;
                }
            }
            if !s.args.is_empty() && !s.jitter.iter().any(|j| *j > 0) {
                return Err(Error::invalid(
                    "each parameterized scale needs positive jitter for fresh batch inputs",
                ));
            }
        }
        for case in &inputs.cases {
            encode_args(&self.parameters, &case.args).map_err(Error::invalid)?;
        }
        Ok(())
    }
}
impl ParameterType {
    fn jitter(&self, v: &Value, delta: i64) -> SqlResult<Value> {
        let out = match self {
            Self::Nullable { items } => return items.jitter(v, delta),
            Self::Int {} | Self::Bigint {} | Self::Numeric {} | Self::Number {} => {
                let n = v
                    .as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    .ok_or("numeric jitter requires a non-null integer base")?;
                let n = n.checked_add(delta).ok_or("SQL jitter overflow")?;
                if v.is_string() {
                    Value::String(n.to_string())
                } else {
                    serde_json::json!(n)
                }
            }
            Self::Text {} | Self::String {} => Value::String(format!(
                "{}_{delta}",
                v.as_str().ok_or("text jitter needs a string")?
            )),
            Self::Timestamptz {} | Self::Date {} => {
                let t = chrono::DateTime::parse_from_rfc3339(
                    v.as_str()
                        .ok_or("timestamp jitter needs an RFC3339 string")?,
                )
                .map_err(|_| "timestamp jitter needs an RFC3339 string")?;
                Value::String(
                    t.checked_add_signed(chrono::TimeDelta::seconds(delta))
                        .ok_or("timestamp jitter overflow")?
                        .to_rfc3339(),
                )
            }
            Self::Array { .. } | Self::Boolean {} => {
                return Err(
                    "array/boolean values must use jitter 0; vary another scalar parameter".into(),
                );
            }
        };
        self.encode(&out)?;
        Ok(out)
    }
    fn pg_type(&self, depth: usize) -> SqlResult<Type> {
        if depth > 5 {
            return Err("SQL parameter depth exceeds 5".into());
        }
        Ok(match self {
            Self::Int {} => Type::INT4,
            Self::Bigint {} => Type::INT8,
            Self::Numeric {} => Type::NUMERIC,
            Self::Number {} => Type::FLOAT8,
            Self::Text {} | Self::String {} => Type::TEXT,
            Self::Timestamptz {} | Self::Date {} => Type::TIMESTAMPTZ,
            Self::Boolean {} => Type::BOOL,
            Self::Nullable { items } => return items.pg_type(depth + 1),
            Self::Array { items } => match items.pg_type(depth + 1)? {
                Type::INT4 => Type::INT4_ARRAY,
                Type::INT8 => Type::INT8_ARRAY,
                Type::NUMERIC => Type::NUMERIC_ARRAY,
                Type::FLOAT8 => Type::FLOAT8_ARRAY,
                Type::TEXT => Type::TEXT_ARRAY,
                Type::TIMESTAMPTZ => Type::TIMESTAMPTZ_ARRAY,
                Type::BOOL => Type::BOOL_ARRAY,
                _ => return Err("nested SQL arrays unsupported".into()),
            },
        })
    }
    fn encode(&self, v: &Value) -> SqlResult<Option<String>> {
        if let Self::Nullable { items } = self {
            return if v.is_null() {
                Ok(None)
            } else {
                items.encode(v)
            };
        }
        let invalid = || {
            format!(
                "invalid value for SQL type {}",
                serde_json::to_string(self).unwrap()
            )
        };
        let out = match self {
            Self::Int {} => v
                .as_i64()
                .filter(|n| i32::try_from(*n).is_ok())
                .map(|n| n.to_string()),
            Self::Bigint {} => v.as_i64().map(|n| n.to_string()).or_else(|| {
                v.as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .map(|n| n.to_string())
            }),
            Self::Numeric {} => v
                .as_str()
                .filter(|s| s.len() <= 256 && s.parse::<f64>().is_ok_and(f64::is_finite))
                .map(str::to_owned)
                .or_else(|| v.as_number().map(ToString::to_string)),
            Self::Number {} => v.as_f64().filter(|n| n.is_finite()).map(|n| n.to_string()),
            Self::Text {} | Self::String {} | Self::Timestamptz {} | Self::Date {} => v
                .as_str()
                .filter(|s| s.len() <= 65536 && !s.contains('\0'))
                .map(str::to_owned),
            Self::Boolean {} => v.as_bool().map(|b| b.to_string()),
            Self::Array { items } => {
                let a = v
                    .as_array()
                    .filter(|a| a.len() <= 4096)
                    .ok_or_else(invalid)?;
                let values: SqlResult<Vec<_>> = a
                    .iter()
                    .map(|v| {
                        Ok(match items.encode(v)? {
                            None => "NULL".into(),
                            Some(s) => {
                                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
                            }
                        })
                    })
                    .collect();
                Some(format!("{{{}}}", values?.join(",")))
            }
            Self::Nullable { .. } => unreachable!(),
        };
        out.map(Some).ok_or_else(invalid)
    }
    // Correctness-only boundary inputs: timed array shape remains caller-owned.
    fn array_boundaries(&self) -> Vec<Value> {
        match self {
            Self::Nullable { items } => items.array_boundaries(),
            Self::Array { items } => [5, 9, 17, 64, 4093, 4096]
                .into_iter()
                .flat_map(|n| {
                    (0..2).map(move |pattern| {
                        Value::Array(
                            (0..n)
                                .map(|i| {
                                    if matches!(&**items, Self::Nullable { .. })
                                        && ((pattern == 1 && i < 4)
                                            || (i >= 4 && i % 7 == pattern + 3))
                                    {
                                        Value::Null
                                    } else {
                                        items.nonzero_value(i)
                                    }
                                })
                                .collect(),
                        )
                    })
                })
                .collect(),
            _ => vec![],
        }
    }
    fn nonzero_value(&self, index: usize) -> Value {
        match self {
            Self::Nullable { items } => items.nonzero_value(index),
            Self::Int {} => serde_json::json!(1 + (index % 7) as i32),
            Self::Bigint {} => Value::String((1 + index % 7).to_string()),
            Self::Numeric {} | Self::Number {} => serde_json::json!(1.25 + (index % 3) as f64),
            Self::Text {} | Self::String {} => Value::String(format!("tail_{index}_雪")),
            Self::Boolean {} => Value::Bool(true),
            Self::Timestamptz {} | Self::Date {} => {
                Value::String("2024-11-03T01:30:00-05:00".into())
            }
            Self::Array { .. } => unreachable!("nested arrays rejected by validation"),
        }
    }
    fn edge(&self, index: usize) -> Value {
        match self {
            Self::Nullable { items } => {
                if index.is_multiple_of(4) {
                    Value::Null
                } else {
                    items.edge(index)
                }
            }
            Self::Int {} => serde_json::json!([0, -1, 1, i32::MIN, i32::MAX][index % 5]),
            Self::Bigint {} => Value::String(
                [
                    "0",
                    "-1",
                    "1",
                    "-9223372036854775808",
                    "9223372036854775807",
                ][index % 5]
                    .into(),
            ),
            Self::Numeric {} | Self::Number {} => {
                serde_json::json!([0.0, -0.5, 1.25, -2147483648.0, 2147483648.0][index % 5])
            }
            Self::Text {} | Self::String {} => {
                Value::String(["", "é", "e\u{301}", "🦀", "NULL", "אב"][index % 6].into())
            }
            Self::Boolean {} => Value::Bool(index.is_multiple_of(2)),
            Self::Date {} | Self::Timestamptz {} => Value::String(
                [
                    "1970-01-01T00:00:00Z",
                    "2024-03-10T01:59:59-05:00",
                    "2024-03-10T03:00:00-04:00",
                    "2024-11-03T01:30:00-04:00",
                    "2024-11-03T01:30:00-05:00",
                    "2024-02-29T00:00:00Z",
                ][index % 6]
                    .into(),
            ),
            Self::Array { items } => {
                Value::Array((0..index % 5).map(|i| items.edge(index + i)).collect())
            }
        }
    }
}

// Imports create only the tool namespace. Explicitly adopted templates may keep
// an existing safe name; the marker and lifecycle checks still gate every clone.
fn template_reference_name(name: &str) -> Result<(), Error> {
    if !identifier(name)
        || name.as_bytes()[0].is_ascii_digit()
        || ["postgres", "template0", "template1"].contains(&name)
        || name.starts_with("snail_run_")
        || name.starts_with("codeopt_run_")
    {
        return Err(Error::invalid(
            "template reference must be a non-system lowercase identifier (<=63 bytes), not a scratch database",
        ));
    }
    Ok(())
}
fn template_name(name: &str) -> Result<(), Error> {
    if !name.starts_with("snail_tpl_") || !identifier(name) {
        return Err(Error::invalid(
            "template must be a tool-only snail_tpl_<name> identifier (<=63 bytes)",
        ));
    }
    Ok(())
}
fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
fn pg_error(e: postgres::Error) -> String {
    // Never include the URL or server DETAIL/context (which can contain secrets).
    e.as_db_error()
        .map(|e| format!("PostgreSQL {}: {}", e.code().code(), e.message()))
        .unwrap_or_else(|| "PostgreSQL connection/protocol failure".into())
}
fn runtime(s: impl Into<String>) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, s)
}
#[derive(Clone, Copy, Default)]
pub struct RunOptions {
    pub allow_remote_plaintext: bool,
    pub progress: bool,
}
fn sql_timing(size: u64, data: &[f64]) -> Option<Timing> {
    crate::execution::summarize(size, data)
}

#[cfg(test)]
fn config(url: &str) -> Result<Config, Error> {
    config_with_options(url, RunOptions::default())
}
struct InterruptState {
    signal: std::sync::atomic::AtomicI32,
    target: std::sync::Mutex<Option<postgres::CancelToken>>,
}
static INTERRUPTS: std::sync::OnceLock<Result<std::sync::Arc<InterruptState>, String>> =
    std::sync::OnceLock::new();
fn install_interrupts() -> Result<(), Error> {
    INTERRUPTS
        .get_or_init(|| {
            let mut signals = signal_hook::iterator::Signals::new([
                signal_hook::consts::SIGINT,
                signal_hook::consts::SIGTERM,
            ])
            .map_err(|e| e.to_string())?;
            let state = std::sync::Arc::new(InterruptState {
                signal: std::sync::atomic::AtomicI32::new(0),
                target: std::sync::Mutex::new(None),
            });
            let thread_state = state.clone();
            std::thread::Builder::new()
                .name("postgres-interrupt".into())
                .spawn(move || {
                    for signal in signals.forever() {
                        thread_state
                            .signal
                            .store(signal, std::sync::atomic::Ordering::SeqCst);
                        let target = thread_state
                            .target
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        // Ordinary thread context, never the async signal handler. Never cancel
                        // the maintenance connection used for DROP, and never terminate sessions.
                        if let Some(token) = target {
                            let _ = token.cancel_query(NoTls);
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(state)
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| runtime(format!("cannot install PostgreSQL signal handling: {e}")))
}
fn interrupt_state() -> Option<&'static std::sync::Arc<InterruptState>> {
    INTERRUPTS.get().and_then(|s| s.as_ref().ok())
}
pub fn check_interrupted() -> Result<(), Error> {
    let signal =
        interrupt_state().map_or(0, |s| s.signal.load(std::sync::atomic::Ordering::SeqCst));
    if signal == 0 {
        Ok(())
    } else {
        Err(Error::new(
            if signal == signal_hook::consts::SIGINT {
                ExitCode::Interrupted
            } else {
                ExitCode::Terminated
            },
            "PostgreSQL run interrupted; no winner emitted",
        ))
    }
}
struct CancelTarget;
impl CancelTarget {
    fn set(client: &Client) -> Self {
        if let Some(s) = interrupt_state() {
            *s.target.lock().unwrap_or_else(|p| p.into_inner()) = Some(client.cancel_token());
        }
        Self
    }
}
impl Drop for CancelTarget {
    fn drop(&mut self) {
        if let Some(s) = interrupt_state() {
            *s.target.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
}

// An evaluation deadline spans transactions and state/fingerprint queries, not
// just one SQL statement. Owned cancellation never targets maintenance cleanup.
struct BudgetCancel {
    stop: std::sync::mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl BudgetCancel {
    fn new(client: &Client, deadline: Option<Instant>) -> Option<Self> {
        let deadline = deadline?;
        let token = client.cancel_token();
        let (stop, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            if matches!(
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                let _ = token.cancel_query(NoTls);
            }
        });
        Some(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for BudgetCancel {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn stale_scratch_name(name: &str, now: u128) -> bool {
    // v1.2 migration only: retain the old namespace's exact safety guards.
    let Some(suffix) = name
        .strip_prefix("snail_run_")
        .or_else(|| name.strip_prefix("codeopt_run_"))
    else {
        return false;
    };
    let Some((pid, stamp)) = suffix.split_once('_') else {
        return false;
    };
    if !identifier(name)
        || pid.is_empty()
        || stamp.is_empty()
        || !pid.bytes().all(|b| b.is_ascii_digit())
        || !stamp.bytes().all(|b| b.is_ascii_digit())
        || pid.parse::<u32>().is_err()
    {
        return false;
    }
    stamp
        .parse::<u128>()
        .ok()
        .and_then(|t| now.checked_sub(t))
        .is_some_and(|age| age > 3_600_000_000_000)
}
fn sweep_stale(admin: &mut Client) -> Result<(), Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::internal("clock", e))?
        .as_nanos();
    let rows=admin.query("SELECT datname FROM pg_database d WHERE datdba=(SELECT oid FROM pg_roles WHERE rolname=current_user) AND NOT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE a.datid=d.oid)",&[]).map_err(|e|runtime(pg_error(e)))?;
    for row in rows {
        check_interrupted()?;
        let name: String = row.get(0);
        if stale_scratch_name(&name, now) {
            // DROP (never FORCE) checks sessions again under PostgreSQL's DB lock.
            if let Err(e) = admin.batch_execute(&format!("DROP DATABASE {}", quote(&name))) {
                if e.code() == Some(&postgres::error::SqlState::OBJECT_IN_USE)
                    || e.code() == Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                {
                    continue;
                }
                return Err(runtime(format!(
                    "stale scratch cleanup failed for {name}: {}",
                    pg_error(e)
                )));
            }
        }
    }
    Ok(())
}

fn config_with_options(url: &str, options: RunOptions) -> Result<Config, Error> {
    let mut c: Config = url.parse().map_err(|_| runtime("invalid --pg-url"))?;
    if !options.allow_remote_plaintext {
        let local_host = |h: &postgres::config::Host| match h {
            postgres::config::Host::Tcp(s) => {
                s.eq_ignore_ascii_case("localhost") || s == "127.0.0.1" || s == "::1"
            }
            #[cfg(unix)]
            postgres::config::Host::Unix(_) => true,
        };
        let local_ip = |a: &std::net::IpAddr| {
            *a == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                || *a == std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        };
        if (c.get_hosts().is_empty() && c.get_hostaddrs().is_empty())
            || !c.get_hosts().iter().all(local_host)
            || !c.get_hostaddrs().iter().all(local_ip)
        {
            return Err(Error::new(
                ExitCode::Usage,
                "NoTls requires localhost/127.0.0.1/::1 or a Unix socket; remote plaintext requires explicit --pg-allow-remote-plaintext (credentials and data are unencrypted)",
            ));
        }
    }
    c.connect_timeout(Duration::from_secs(1));
    c.application_name("snail");
    Ok(c)
}
/// Read-only catalog diagnostic; the caller bounds connection/query wall time.
pub fn doctor_postgres(url: &str, allow_remote_plaintext: bool) -> Result<bool, Error> {
    let config = config_with_options(
        url,
        RunOptions {
            allow_remote_plaintext,
            progress: false,
        },
    )?;
    let mut client = config
        .connect(NoTls)
        .map_err(|_| runtime("PostgreSQL connection failed"))?;
    client
        .batch_execute("SET statement_timeout='1s'; SET default_transaction_read_only=on")
        .map_err(|_| runtime("PostgreSQL setup failed"))?;
    client
        .query_one(
            "SELECT rolcreatedb OR rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user",
            &[],
        )
        .map(|r| r.get(0))
        .map_err(|_| runtime("PostgreSQL role check failed"))
}

fn admin(c: &Config, template: &str) -> Result<Client, Error> {
    if c.get_dbname()
        .is_none_or(|db| db == template || db.starts_with("snail_run_"))
    {
        return Err(Error::new(
            ExitCode::Usage,
            "--pg-url must name a maintenance database, not the template/scratch",
        ));
    }
    let mut client = c.connect(NoTls).map_err(|e| runtime(pg_error(e)))?;
    client
        .batch_execute("SET statement_timeout='2s'; SET lock_timeout='500ms'")
        .map_err(|e| runtime(pg_error(e)))?;
    Ok(client)
}
fn idle_template(client: &mut Client, name: &str) -> Result<(), Error> {
    let row = client
        .query_one(
            "SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE datname=$1",
            &[&name],
        )
        .map_err(|e| runtime(pg_error(e)))?;
    if row.get::<_, i64>(0) > 0 {
        return Err(runtime(
            "template has open connections; close them yourself; snail never terminates sessions",
        ));
    }
    Ok(())
}

// Dumps are trusted schema/data, not an escape hatch to database, role, server,
// filesystem or network administration. This is intentionally not a psql parser.
fn validate_import(dump: &str) -> Result<(), Error> {
    struct ImportPolicy;
    impl Visitor for ImportPolicy {
        type Break = String;
        fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<String> {
            let safe = matches!(
                s,
                Statement::CreateTable(_)
                    | Statement::CreateIndex(_)
                    | Statement::Insert(_)
                    | Statement::Query(_)
            ) || matches!(
                s,
                Statement::Drop {
                    object_type: ast::ObjectType::Table | ast::ObjectType::Index,
                    ..
                }
            );
            if safe {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break("template import accepts only public CREATE TABLE/INDEX, INSERT, SELECT and DROP TABLE/INDEX".into())
            }
        }
        fn pre_visit_relation(&mut self, n: &ObjectName) -> ControlFlow<String> {
            Policy::new(false).pre_visit_relation(n)
        }
        fn pre_visit_query(&mut self, q: &ast::Query) -> ControlFlow<String> {
            Policy::new(false).pre_visit_query(q)
        }
        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<String> {
            if matches!(e,Expr::Function(f) if f.name.to_string().eq_ignore_ascii_case("generate_series"))
            {
                return ControlFlow::Continue(());
            }
            Policy::new(false).pre_visit_expr(e)
        }
        fn pre_visit_table_factor(&mut self, t: &TableFactor) -> ControlFlow<String> {
            if matches!(t,TableFactor::Table{name,args:Some(_),..} if name.to_string().eq_ignore_ascii_case("generate_series"))
            {
                return ControlFlow::Continue(());
            }
            Policy::new(false).pre_visit_table_factor(t)
        }
    }
    let statements = Parser::parse_sql(&PostgreSqlDialect {}, dump)
        .map_err(|e| Error::new(ExitCode::Unsupported, format!("template SQL parse: {e}")))?;
    for stmt in statements {
        if let ControlFlow::Break(e) = stmt.visit(&mut ImportPolicy) {
            return Err(Error::new(ExitCode::Unsupported, e));
        }
    }
    Ok(())
}

/// Explicit trusted plain-SQL dump import. Never automatic, and never overwrites
/// an unmarked database. All dump commands execute only on this template.
pub fn refresh_template(url: &str, name: &str, dump: &str) -> Result<(), Error> {
    refresh_template_with_options(url, name, dump, RunOptions::default())
}
pub fn refresh_template_with_options(
    url: &str,
    name: &str,
    dump: &str,
    options: RunOptions,
) -> Result<(), Error> {
    validate_import(dump)?;
    template_name(name)?;
    let c = config_with_options(url, options)?;
    install_interrupts()?;
    let mut a = admin(&c, name)?;
    sweep_stale(&mut a)?;
    idle_template(&mut a, name)?;
    let exists = a
        .query_opt(
            "SELECT shobj_description(oid,'pg_database') FROM pg_database WHERE datname=$1",
            &[&name],
        )
        .map_err(|e| runtime(pg_error(e)))?;
    let fresh = exists.is_none();
    if let Some(row) = exists {
        if row.get::<_, Option<String>>(0).as_deref() != Some(MARKER) {
            return Err(runtime("refusing to refresh unmarked database"));
        }
    } else {
        a.batch_execute(&format!(
            "CREATE DATABASE {} TEMPLATE template0",
            quote(name)
        ))
        .map_err(|e| runtime(pg_error(e)))?;
    }
    let result = (|| {
        let mut target = c.clone();
        target.dbname(name);
        let mut target = target.connect(NoTls).map_err(|e| runtime(pg_error(e)))?;
        let _cancel = CancelTarget::set(&target);
        check_interrupted()?;
        let mut tx = target.transaction().map_err(|e| runtime(pg_error(e)))?;
        tx.batch_execute("SET LOCAL statement_timeout='60s'; SET LOCAL lock_timeout='1s'; SET LOCAL standard_conforming_strings=on; SET LOCAL search_path=public")
            .map_err(|e| runtime(pg_error(e)))?;
        tx.batch_execute(dump).map_err(|e| runtime(pg_error(e)))?;
        tx.batch_execute(&format!(
            "COMMENT ON DATABASE {} IS '{}'",
            quote(name),
            MARKER
        ))
        .map_err(|e| runtime(pg_error(e)))?;
        check_interrupted()?;
        tx.commit().map_err(|e| runtime(pg_error(e)))?;
        Ok(())
    })();
    let result = check_interrupted().and(result);
    if result.is_err() && fresh {
        a.batch_execute(&format!("DROP DATABASE {}", quote(name)))
            .map_err(|e| {
                runtime(format!(
                    "template import failed and cleanup failed: {}",
                    pg_error(e)
                ))
            })?;
    }
    result
}

// Initial preflight and same-OID locked recheck use this complete validator.
fn adoption_state(client: &mut impl postgres::GenericClient, name: &str) -> Result<u32, Error> {
    let row=client.query_opt("SELECT d.oid, d.datdba=(SELECT oid FROM pg_catalog.pg_roles WHERE rolname=current_user), EXISTS(SELECT 1 FROM pg_catalog.pg_stat_activity WHERE datid=d.oid), (SELECT rolcreatedb OR rolsuper FROM pg_catalog.pg_roles WHERE rolname=current_user), d.datistemplate, d.datallowconn, pg_catalog.shobj_description(d.oid,'pg_database') FROM pg_catalog.pg_database d WHERE datname=$1",&[&name]).map_err(|e|runtime(pg_error(e)))?
        .ok_or_else(||runtime("cannot adopt: database does not exist on the --pg-url server"))?;
    if !row.get::<_, bool>(1) {
        return Err(runtime(
            "cannot adopt: database is not owned by the connected role",
        ));
    }
    if row.get::<_, bool>(2) {
        return Err(runtime(
            "cannot adopt: database has open connections; close them yourself; no sessions were terminated",
        ));
    }
    if !row.get::<_, bool>(3) {
        return Err(runtime(
            "cannot adopt: connected role requires CREATEDB permission",
        ));
    }
    if row.get::<_, bool>(4) {
        return Err(runtime(
            "cannot adopt: database is already a PostgreSQL template (datistemplate=true)",
        ));
    }
    if !row.get::<_, bool>(5) {
        return Err(runtime(
            "cannot adopt: database disallows connections (datallowconn=false)",
        ));
    }
    if row
        .get::<_, Option<String>>(6)
        .as_deref()
        .is_some_and(|comment| comment != MARKER)
    {
        return Err(runtime(
            "cannot adopt: database has an existing comment other than the tool marker; it was not overwritten",
        ));
    }
    Ok(row.get(0))
}
/// Mark exactly one existing, idle, role-owned database on the supplied server.
/// No discovery, scratch sweep, target connection, import, creation or DROP.
pub fn adopt_template(url: &str, name: &str) -> Result<(), Error> {
    adopt_template_with_options(url, name, RunOptions::default())
}
pub fn adopt_template_with_options(
    url: &str,
    name: &str,
    options: RunOptions,
) -> Result<(), Error> {
    template_reference_name(name)?;
    let c = config_with_options(url, options)?;
    install_interrupts()?;
    let mut a = admin(&c, name)?;
    let _cancel = CancelTarget::set(&a);
    let oid = adoption_state(&mut a, name)?;
    check_interrupted()?;
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::internal("clock", e))?
        .as_nanos()
        .try_into()
        .map_err(|_| runtime("adoption name clock exhausted"))?;
    let nonce = next_scratch_nonce(&SCRATCH_NONCE, clock)?;
    let temporary = format!("snail_adopt_{}_{nonce}", std::process::id());
    let mut tx = a.transaction().map_err(|e| runtime(pg_error(e)))?;
    // PostgreSQL RENAME obtains the database object's AccessExclusiveLock and
    // retains it until commit, excluding startup's RowExclusiveLock. A catalog
    // check followed by COMMENT alone would race new connections. Both renames
    // affect the same OID inside this one transaction; name/properties/data are
    // unchanged at commit, and any error rolls the entire operation back.
    tx.batch_execute(&format!(
        "ALTER DATABASE {} RENAME TO {}; ALTER DATABASE {} RENAME TO {}",
        quote(name),
        quote(&temporary),
        quote(&temporary),
        quote(name)
    ))
    .map_err(|e| {
        if e.code() == Some(&postgres::error::SqlState::OBJECT_IN_USE) {
            runtime("cannot adopt: database has open connections or prepared transactions")
        } else if e.code() == Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE) {
            runtime(
                "cannot adopt: database is busy with a connection or concurrent database operation",
            )
        } else {
            runtime(format!("cannot lock adoption target: {}", pg_error(e)))
        }
    })?;
    if adoption_state(&mut tx, name)? != oid {
        return Err(runtime(
            "cannot adopt: database identity changed during adoption",
        ));
    }
    tx.batch_execute(&format!(
        "COMMENT ON DATABASE {} IS '{}'",
        quote(name),
        MARKER
    ))
    .map_err(|e| runtime(pg_error(e)))?;
    check_interrupted()?;
    tx.commit().map_err(|e| runtime(pg_error(e)))
}

// Same-process clones may observe the same wall-clock tick (macOS clocks
// commonly resolve to microseconds). Preserve the pid_epoch-nanos namespace,
// but never reuse a timestamp within this process, even after clock rollback.
fn next_scratch_nonce(counter: &std::sync::atomic::AtomicU64, now: u64) -> Result<u64, Error> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut previous = counter.load(Relaxed);
    loop {
        let next = previous
            .checked_add(1)
            .ok_or_else(|| runtime("scratch name sequence exhausted"))?
            .max(now);
        match counter.compare_exchange_weak(previous, next, Relaxed, Relaxed) {
            Ok(_) => return Ok(next),
            Err(actual) => previous = actual,
        }
    }
}
static SCRATCH_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Scratch {
    cleaned: bool,
    admin: Client,
    name: String,
    config: Config,
}
impl Scratch {
    fn create(c: Config, template: &str, deadline: Option<Instant>) -> Result<Self, Error> {
        let mut a = admin(&c, template)?;
        let _budget = BudgetCancel::new(&a, deadline);
        sweep_stale(&mut a)?;
        idle_template(&mut a, template)?;
        let row = a
            .query_opt(
                "SELECT shobj_description(oid,'pg_database') FROM pg_database WHERE datname=$1",
                &[&template],
            )
            .map_err(|e| runtime(pg_error(e)))?
            .ok_or_else(|| {
                runtime("tool-only template does not exist; import it explicitly with pg-template")
            })?;
        if row.get::<_, Option<String>>(0).as_deref() != Some(MARKER) {
            return Err(runtime(
                "template is not marked tool-only; use pg-template to create it",
            ));
        }
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Error::internal("clock", e))?
            .as_nanos()
            .try_into()
            .map_err(|_| runtime("scratch name clock exhausted"))?;
        let nonce = next_scratch_nonce(&SCRATCH_NONCE, clock)?;
        let name = format!("snail_run_{}_{nonce}", std::process::id());
        a.batch_execute(&format!(
            "CREATE DATABASE {} TEMPLATE {}",
            quote(&name),
            quote(template)
        ))
        .map_err(|e| {
            runtime(format!(
                "cannot clone template (it must have no connections): {}",
                pg_error(e)
            ))
        })?;
        let mut target = c;
        target.dbname(&name);
        Ok(Self {
            cleaned: false,
            admin: a,
            name,
            config: target,
        })
    }
    fn cleanup(&mut self) -> Result<(), Error> {
        if self.cleaned {
            return Ok(());
        }
        // DROP DATABASE synchronously forces a checkpoint. Its storage-I/O
        // budget is independent of query timing; contention still fails fast,
        // and ordinary non-FORCE DROP never terminates other sessions.
        self.admin
            .batch_execute("SET statement_timeout='30s'; SET lock_timeout='500ms'")
            .map_err(|e| runtime(pg_error(e)))?;
        self.admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {}", quote(&self.name)))
            .map_err(|e| {
                runtime(format!(
                    "scratch cleanup failed for {}: {}",
                    self.name,
                    pg_error(e)
                ))
            })?;
        self.cleaned = true;
        Ok(())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

// Query identity maps preserve nonrecursive CTE visibility: each definition sees
// only preceding siblings, while the main body sees all local definitions.
struct Policy {
    writing: bool,
    tables: BTreeSet<String>,
    write_tables: BTreeSet<String>,
    scopes: Vec<BTreeSet<String>>,
    cte_scopes: BTreeMap<usize, BTreeSet<String>>,
    function_relations: BTreeSet<usize>,
    temporal_parameters: BTreeSet<usize>,
    explicit_text_literals: BTreeSet<usize>,
}
impl Policy {
    fn new(writing: bool) -> Self {
        Self {
            writing,
            tables: BTreeSet::new(),
            write_tables: BTreeSet::new(),
            scopes: vec![],
            cte_scopes: BTreeMap::new(),
            function_relations: BTreeSet::new(),
            temporal_parameters: BTreeSet::new(),
            explicit_text_literals: BTreeSet::new(),
        }
    }
    fn exempt_literal(&mut self, e: &Expr) {
        match e {
            Expr::Nested(e) => self.exempt_literal(e),
            Expr::Value(_) => {
                self.explicit_text_literals
                    .insert(e as *const Expr as usize);
            }
            _ => {}
        }
    }
    fn known_temporal(&self, e: &Expr) -> bool {
        match e {
            Expr::Nested(e) => self.known_temporal(e),
            Expr::Cast { data_type, .. } => temporal_type(&data_type.to_string()),
            Expr::TypedString(s) => temporal_type(&s.data_type.to_string()),
            Expr::Value(v) => match &v.value {
                ast::Value::Placeholder(p) => p
                    .strip_prefix('$')
                    .and_then(|p| p.parse::<usize>().ok())
                    .is_some_and(|n| self.temporal_parameters.contains(&n)),
                ast::Value::Null => true,
                _ => false,
            },
            Expr::Function(f) => ["to_date", "to_timestamp", "date_trunc"]
                .contains(&f.name.to_string().to_ascii_lowercase().as_str()),
            Expr::AtTimeZone { timestamp, .. } => self.known_temporal(timestamp),
            _ => false,
        }
    }
    fn temporal_cast_source(&self, e: &Expr, target: &str) -> bool {
        match e {
            Expr::Nested(e) => self.temporal_cast_source(e, target),
            Expr::Value(v) if literal_text(&v.value).is_some() => {
                fixed_temporal_for_type(literal_text(&v.value).unwrap(), target)
            }
            _ => self.known_temporal(e),
        }
    }
    fn relation(&mut self, n: &ObjectName, physical: bool) -> ControlFlow<String> {
        let name = n.to_string();
        let table = name.strip_prefix("public.").unwrap_or(&name);
        if !identifier(table) {
            return ControlFlow::Break("only unquoted public table identifiers are allowed; cross-database/schema access forbidden".into());
        }
        if physical {
            self.write_tables.insert(table.into());
        }
        if physical
            || name.starts_with("public.")
            || !self.scopes.last().is_some_and(|s| s.contains(table))
        {
            self.tables.insert(table.into());
        }
        ControlFlow::Continue(())
    }
}
fn json_table_function(n: &str) -> bool {
    [
        "json_array_elements",
        "json_array_elements_text",
        "json_each",
        "json_each_text",
        "json_object_keys",
        "jsonb_array_elements",
        "jsonb_array_elements_text",
        "jsonb_each",
        "jsonb_each_text",
        "jsonb_object_keys",
        "jsonb_path_query",
    ]
    .contains(&n)
}
fn function_args(f: &ast::Function) -> Option<Vec<&Expr>> {
    let ast::FunctionArguments::List(args) = &f.args else {
        return None;
    };
    args.args
        .iter()
        .map(|a| match a {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e))
            | ast::FunctionArg::Named {
                arg: ast::FunctionArgExpr::Expr(e),
                ..
            } => Some(e),
            _ => None,
        })
        .collect()
}
fn refusal_object_name(name: &ObjectName) -> String {
    name.0
        .iter()
        .map(|part| match part {
            ast::ObjectNamePart::Identifier(ident) => ident.to_string(),
            ast::ObjectNamePart::Function(function) => function.name.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}
fn refusal_type_name(data_type: &ast::DataType) -> String {
    match data_type {
        // Use the actual identifier, which may contain parentheses when quoted.
        ast::DataType::Custom(name, _) | ast::DataType::NamedTable { name, .. } => {
            refusal_object_name(name)
        }
        ast::DataType::Array(ast::ArrayElemTypeDef::SquareBracket(element, _)) => {
            refusal_type_name(element)
        }
        ast::DataType::Interval { .. } => "INTERVAL".into(),
        // Other built-ins render a fixed type name before any modifiers.
        _ => data_type
            .to_string()
            .split(['(', '<'])
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_owned(),
    }
}
fn refused_expression(e: &Expr) -> String {
    let item = match e {
        Expr::Function(f) => format!("function {}", refusal_object_name(&f.name)),
        Expr::BinaryOp { op, .. }
        | Expr::AnyOp { compare_op: op, .. }
        | Expr::AllOp { compare_op: op, .. } => format!("operator {op}"),
        Expr::UnaryOp { op, .. } => format!("operator {op}"),
        Expr::Cast { data_type, .. } => format!("type {}", refusal_type_name(data_type)),
        Expr::TypedString(s) => format!("type {}", refusal_type_name(&s.data_type)),
        _ => "SQL expression".into(),
    };
    format!("{item} is outside the safe allowlist")
}
fn explicit_format(f: &ast::Function) -> bool {
    function_args(f).is_some_and(|a| {
        a.len() == 2
            && matches!(a[1],Expr::Value(v) if literal_text(&v.value).is_some_and(|s|!s.is_empty()))
    })
}
fn temporal_type(t: &str) -> bool {
    let t = t.to_ascii_uppercase();
    t == "DATE"
        || t.starts_with("TIMESTAMP")
        || t == "TIMESTAMPTZ"
        || t == "TIME"
        || t == "TIMETZ"
        || t.starts_with("TIME WITH")
}
fn literal_text(v: &ast::Value) -> Option<&str> {
    // The parser decodes PostgreSQL E and default U& escapes before visiting.
    match v {
        ast::Value::SingleQuotedString(s)
        | ast::Value::EscapedStringLiteral(s)
        | ast::Value::UnicodeStringLiteral(s) => Some(s),
        ast::Value::DollarQuotedString(s) => Some(&s.value),
        _ => None,
    }
}
fn relative_keyword(v: &ast::Value) -> bool {
    literal_text(v).is_some_and(|s| {
        ["now", "today", "tomorrow", "yesterday"]
            .iter()
            .any(|k| s.trim().eq_ignore_ascii_case(k))
    })
}
fn fixed_temporal_special(s: &str) -> bool {
    ["epoch", "infinity", "-infinity", "allballs"]
        .iter()
        .any(|v| s.trim().eq_ignore_ascii_case(v))
}
fn fixed_temporal_literal(s: &str) -> bool {
    if fixed_temporal_special(s) {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|i| bytes[*i].is_ascii_digit())
        && (bytes.len() == 10 || b"Tt ".contains(&bytes[10]))
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || b"-+:/ .TZtz".contains(b))
}
fn fixed_temporal_for_type(s: &str, t: &str) -> bool {
    if fixed_temporal_special(s) {
        return true;
    }
    let t = t.to_ascii_uppercase();
    if t.starts_with("TIME") && !t.starts_with("TIMESTAMP") {
        let b = s.as_bytes();
        return b.len() >= 5
            && b[0].is_ascii_digit()
            && b[1].is_ascii_digit()
            && b[2] == b':'
            && b[3].is_ascii_digit()
            && b[4].is_ascii_digit()
            && b.iter()
                .all(|b| b.is_ascii_digit() || b"-+:. TZtz".contains(b));
    }
    fixed_temporal_literal(s)
}
fn no_relative_temporal_literal(e: &Expr) -> bool {
    match e {
        Expr::Nested(e) => no_relative_temporal_literal(e),
        Expr::Value(v) => {
            !matches!(&v.value,ast::Value::SingleQuotedString(s) if !fixed_temporal_literal(s))
        }
        _ => true,
    }
}
fn temporal_parameter(p: &ParameterType) -> bool {
    match p {
        ParameterType::Timestamptz {} | ParameterType::Date {} => true,
        ParameterType::Nullable { items } => temporal_parameter(items),
        _ => false,
    }
}

impl Visitor for Policy {
    type Break = String;
    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<String> {
        if !matches!(s, Statement::Query(_))
            && !(self.writing
                && matches!(
                    s,
                    Statement::Update { .. } | Statement::Delete(_) | Statement::Insert(_)
                ))
        {
            return ControlFlow::Break("only SELECT (or explicit writing INSERT/UPDATE/DELETE) is permitted; DDL/COPY/multiple statements forbidden".into());
        }
        match s {
            Statement::Insert(i) => {
                if i.or.is_some()
                    || i.ignore
                    || i.overwrite
                    || i.source.is_none()
                    || !i.assignments.is_empty()
                    || i.partitioned.is_some()
                    || !i.after_columns.is_empty()
                    || i.on.is_some()
                    || i.replace_into
                    || i.priority.is_some()
                    || i.insert_alias.is_some()
                    || i.settings.is_some()
                    || i.format_clause.is_some()
                {
                    return ControlFlow::Break(
                        "only PostgreSQL INSERT VALUES/SELECT with optional RETURNING is supported"
                            .into(),
                    );
                }
                let ast::TableObject::TableName(n) = &i.table else {
                    return ControlFlow::Break("INSERT requires a public table".into());
                };
                self.relation(n, true)?;
            }
            Statement::Update { table, .. } => {
                if let TableFactor::Table { name, .. } = &table.relation {
                    self.relation(name, true)?;
                }
            }
            Statement::Delete(d) => {
                let (ast::FromTable::WithFromKeyword(tables)
                | ast::FromTable::WithoutKeyword(tables)) = &d.from;
                for t in tables {
                    if let TableFactor::Table { name, .. } = &t.relation {
                        self.relation(name, true)?;
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_query(&mut self, q: &ast::Query) -> ControlFlow<String> {
        if q.with.as_ref().is_some_and(|w| w.recursive) {
            return ControlFlow::Break(
                "WITH RECURSIVE is unsupported: no proven recursion bound".into(),
            );
        }
        let mut visible = self
            .cte_scopes
            .remove(&(q as *const ast::Query as usize))
            .unwrap_or_else(|| self.scopes.last().cloned().unwrap_or_default());
        if let Some(w) = &q.with {
            let mut local = BTreeSet::new();
            for c in &w.cte_tables {
                let name = &c.alias.name;
                if name.quote_style.is_some()
                    || !identifier(&name.value)
                    || !local.insert(name.value.clone())
                    || c.from.is_some()
                {
                    return ControlFlow::Break(
                        "CTEs require distinct unquoted public-style names and PostgreSQL syntax"
                            .into(),
                    );
                }
                self.cte_scopes
                    .insert(&*c.query as *const ast::Query as usize, visible.clone());
                visible.insert(name.value.clone());
            }
        }
        self.scopes.push(visible);
        if !q.locks.is_empty()
            || q.for_clause.is_some()
            || q.settings.is_some()
            || q.format_clause.is_some()
            || !q.pipe_operators.is_empty()
        {
            return ControlFlow::Break(
                "locking clauses and non-PostgreSQL query extensions are unsupported".into(),
            );
        }
        fn safe_set(s: &SetExpr, writing: bool) -> bool {
            match s {
                SetExpr::Select(s) => s.into.is_none(),
                SetExpr::Query(_) => true,
                SetExpr::SetOperation { left, right, .. } => {
                    safe_set(left, writing) && safe_set(right, writing)
                }
                SetExpr::Values(_) => true,
                SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) => writing,
                _ => false,
            }
        }
        if !safe_set(&q.body, self.writing) {
            return ControlFlow::Break(
                "query must be SELECT/VALUES without INTO (data-modifying CTEs require writing)"
                    .into(),
            );
        }
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<String> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }
    fn pre_visit_relation(&mut self, n: &ObjectName) -> ControlFlow<String> {
        if self
            .function_relations
            .contains(&(n as *const ObjectName as usize))
        {
            return ControlFlow::Continue(());
        }
        self.relation(n, false)
    }
    fn pre_visit_table_factor(&mut self, t: &TableFactor) -> ControlFlow<String> {
        if let TableFactor::Table {
            name,
            args: Some(_),
            version: None,
            sample: None,
            ..
        } = t
            && json_table_function(&name.to_string().to_ascii_lowercase())
        {
            self.function_relations
                .insert(name as *const ObjectName as usize);
            return ControlFlow::Continue(());
        }
        if !matches!(
            t,
            TableFactor::Table {
                args: None,
                version: None,
                sample: None,
                ..
            } | TableFactor::Derived { .. }
                | TableFactor::NestedJoin { .. }
        ) {
            return ControlFlow::Break(
                "table functions, samples and foreign relation forms forbidden".into(),
            );
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<String> {
        let safe = match e {
            Expr::Function(f) => {
                let n = f.name.to_string().to_ascii_lowercase();
                if ["to_char", "to_date", "to_timestamp"].contains(&n.as_str()) {
                    if explicit_format(f) {
                        for (i, arg) in function_args(f).unwrap().into_iter().enumerate() {
                            if n != "to_char" || i == 1 {
                                self.exempt_literal(arg);
                            }
                        }
                    }
                    return if explicit_format(f) {
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break("date/time formatting requires an explicit nonempty literal format and two arguments".into())
                    };
                }
                if ["date_trunc", "date_part", "age"].contains(&n.as_str())
                    && !function_args(f).is_some_and(|a| {
                        a.iter()
                            .skip(usize::from(n != "age"))
                            .all(|e| no_relative_temporal_literal(e))
                    })
                {
                    return ControlFlow::Break(
                        "relative or incomplete temporal literals are refused".into(),
                    );
                }
                if n == "age" && !function_args(f).is_some_and(|a| a.len() == 2) {
                    return ControlFlow::Break("age requires two explicit dates; clock-dependent one-argument age is refused".into());
                }
                if ["btrim", "ltrim", "rtrim"].contains(&n.as_str()) {
                    // All built-in overloads are immutable. PostgreSQL checks
                    // the argument types during typed preparation, as for lower.
                    function_args(f).is_some_and(|args| (1..=2).contains(&args.len()))
                } else {
                    json_table_function(&n)
                        || [
                            "date_trunc",
                            "date_part",
                            "age",
                            "make_interval",
                            "json_build_object",
                            "jsonb_build_object",
                            "json_build_array",
                            "jsonb_build_array",
                            "json_agg",
                            "jsonb_agg",
                            "json_object_agg",
                            "jsonb_object_agg",
                            "to_json",
                            "to_jsonb",
                            "array_to_json",
                            "row_to_json",
                            "json_array_length",
                            "jsonb_array_length",
                            "json_typeof",
                            "jsonb_typeof",
                            "json_extract_path",
                            "json_extract_path_text",
                            "jsonb_extract_path",
                            "jsonb_extract_path_text",
                            "json_strip_nulls",
                            "jsonb_strip_nulls",
                            "jsonb_set",
                            "jsonb_insert",
                            "jsonb_path_exists",
                            "jsonb_path_match",
                            "jsonb_path_query_array",
                            "jsonb_path_query_first",
                            "count",
                            "sum",
                            "avg",
                            "min",
                            "max",
                            "coalesce",
                            "nullif",
                            "lower",
                            "upper",
                            "length",
                            "abs",
                            "round",
                            "array_agg",
                            "cardinality",
                            "unnest",
                            "greatest",
                            "least",
                        ]
                        .contains(&n.as_str())
                }
            }
            Expr::Trim {
                trim_characters, ..
            } => trim_characters.is_none(),
            Expr::Cast {
                data_type, expr, ..
            } => {
                if data_type.to_string().eq_ignore_ascii_case("TEXT") {
                    self.exempt_literal(expr);
                }
                safe_cast(&data_type.to_string())
                    && (!temporal_type(&data_type.to_string())
                        || self.temporal_cast_source(expr, &data_type.to_string()))
            }
            Expr::TypedString(s) => {
                if relative_keyword(&s.value.value)
                    && !s.data_type.to_string().eq_ignore_ascii_case("TEXT")
                {
                    return ControlFlow::Break(
                        "relative date keywords are refused because they read the clock".into(),
                    );
                }
                safe_cast(&s.data_type.to_string())
                    && (!temporal_type(&s.data_type.to_string())
                        || matches!(&s.value.value,ast::Value::SingleQuotedString(v) if fixed_temporal_for_type(v,&s.data_type.to_string())))
            }
            Expr::BinaryOp { op, .. } => [
                "+", "-", "*", "/", "%", "=", "<>", "!=", "<", ">", "<=", ">=", "AND", "OR", "||",
                "->", "->>", "#>", "#>>", "@>", "<@", "?", "?|", "?&", "@?", "@@", "#-",
            ]
            .contains(&op.to_string().as_str()),
            Expr::UnaryOp { op, .. } => ["+", "-", "NOT"].contains(&op.to_string().as_str()),
            Expr::CompoundFieldAccess { access_chain, .. } => access_chain
                .iter()
                .all(|a| matches!(a, ast::AccessExpr::Subscript(_))),
            Expr::Identifier(i) if i.value.eq_ignore_ascii_case("default") => false,
            Expr::AnyOp { compare_op, .. } | Expr::AllOp { compare_op, .. } => {
                ["=", "<>", "!=", "<", ">", "<=", ">="].contains(&compare_op.to_string().as_str())
            }
            Expr::Value(v) => {
                if relative_keyword(&v.value)
                    && !self
                        .explicit_text_literals
                        .contains(&(e as *const Expr as usize))
                {
                    return ControlFlow::Break("relative date keywords are refused because they read the clock; use explicitly typed text for text-only values".into());
                }
                true
            }
            Expr::Extract { expr, .. } => no_relative_temporal_literal(expr),
            Expr::AtTimeZone { timestamp, .. } => no_relative_temporal_literal(timestamp),
            Expr::Interval(_)
            | Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Nested(_)
            | Expr::Case { .. }
            | Expr::Exists { .. }
            | Expr::Subquery(_)
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::Between { .. }
            | Expr::Array(_)
            | Expr::Tuple(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotTrue(_)
            | Expr::IsNotFalse(_)
            | Expr::IsDistinctFrom(..)
            | Expr::IsNotDistinctFrom(..)
            | Expr::Like { .. }
            | Expr::ILike { .. } => true,
            _ => false,
        };
        if safe {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(refused_expression(e))
        }
    }
}
fn safe_cast(t: &str) -> bool {
    let upper = t.to_ascii_uppercase();
    if let Some((base, args)) = upper.split_once('(') {
        return ["NUMERIC", "DECIMAL"].contains(&base)
            && args.ends_with(')')
            && args[..args.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b',' || b == b' ');
    }
    [
        "INT",
        "INTEGER",
        "INT4",
        "BIGINT",
        "INT8",
        "NUMERIC",
        "DECIMAL",
        "TEXT",
        "BOOLEAN",
        "BOOL",
        "DOUBLE PRECISION",
        "FLOAT8",
        "DATE",
        "TIMESTAMP",
        "TIMESTAMP WITHOUT TIME ZONE",
        "TIME",
        "TIME WITH TIME ZONE",
        "TIME WITHOUT TIME ZONE",
        "TIMETZ",
        "INTERVAL",
        "JSON",
        "JSONB",
        "JSONPATH",
        "TIMESTAMPTZ",
        "TIMESTAMP WITH TIME ZONE",
        "INT[]",
        "INTEGER[]",
        "BIGINT[]",
        "TEXT[]",
    ]
    .contains(&t.to_ascii_uppercase().as_str())
}
#[derive(Debug)]
struct Checked {
    tables: BTreeSet<String>,
    write_tables: BTreeSet<String>,
    ordered: bool,
}
#[cfg(test)]
fn check_sql(code: &str, writing: bool) -> SqlResult<Checked> {
    check_sql_with_parameters(code, writing, &[])
}
pub(crate) fn parse_query_sql(code: &str) -> Result<Vec<Statement>, ParserError> {
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, code).tokenize_with_location()?;
    let mut normalized = Vec::with_capacity(tokens.len());
    // sqlparser requires an expression before FROM in TRIM. Supply the
    // default space when omitted, only in the AST input. PostgreSQL still
    // prepares the original SQL and resolves its built-in argument types.
    enum TrimPrefix {
        Other,
        Name,
        Open,
        Direction,
    }
    use TrimPrefix::*;
    let mut prefix = Other;
    for token in tokens {
        prefix = match (&token.token, prefix) {
            (Token::Whitespace(_), previous) => previous,
            (Token::Word(w), _) if w.keyword == Keyword::TRIM => Name,
            (Token::LParen, Name) => Open,
            (Token::Word(w), Open)
                if matches!(
                    w.keyword,
                    Keyword::LEADING | Keyword::TRAILING | Keyword::BOTH
                ) =>
            {
                Direction
            }
            (Token::Word(w), Open | Direction) if w.keyword == Keyword::FROM => {
                normalized.push(TokenWithSpan::new(
                    Token::SingleQuotedString(" ".into()),
                    token.span,
                ));
                Other
            }
            _ => Other,
        };
        normalized.push(token);
    }
    Parser::new(&dialect)
        .with_tokens_with_locations(normalized)
        .parse_statements()
}
fn check_sql_with_parameters(
    code: &str,
    writing: bool,
    parameters: &[ParameterType],
) -> SqlResult<Checked> {
    if code.len() > 256 * 1024 {
        return Err("SQL exceeds 256 KiB".into());
    }
    let statements = parse_query_sql(code).map_err(|e| format!("SQL parse refused: {e}"))?;
    if statements.len() != 1 {
        return Err("exactly one SQL statement is required".into());
    }
    let mut p = Policy::new(writing);
    p.temporal_parameters = parameters
        .iter()
        .enumerate()
        .filter_map(|(i, t)| temporal_parameter(t).then_some(i + 1))
        .collect();
    if let ControlFlow::Break(e) = statements.visit(&mut p) {
        return Err(e);
    }
    fn ordered_query(q: &ast::Query) -> bool {
        q.order_by.is_some() || matches!(&*q.body,SetExpr::Query(inner) if ordered_query(inner))
    }
    let ordered = matches!(&statements[0],Statement::Query(q) if ordered_query(q));
    Ok(Checked {
        tables: p.tables,
        write_tables: p.write_tables,
        ordered,
    })
}

struct Prepared {
    inner: PgPrepared,
    packed: bool,
    trace: Option<crate::timing_trace::Actor>,
}
impl Prepared {
    fn columns(&self) -> &[postgres::Column] {
        self.inner.columns()
    }
}
fn packed_args(args: &[Parameter]) -> Vec<Parameter> {
    let values = args
        .iter()
        .map(|p| match &p.0 {
            None => "NULL".to_owned(),
            Some(v) => format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")),
        })
        .collect::<Vec<_>>();
    vec![Parameter(Some(format!("{{{}}}", values.join(","))))]
}
fn variant_types(pg: &PostgresOptions, packed: bool) -> SqlResult<Vec<Type>> {
    if packed {
        let item = pg.parameters.first().ok_or("missing IN parameter")?;
        let json = serde_json::json!({"type":"array","items":item});
        let array: ParameterType =
            serde_json::from_value(json).map_err(|_| "invalid IN array type")?;
        Ok(vec![array.pg_type(0)?])
    } else {
        pg.parameters.iter().map(|p| p.pg_type(0)).collect()
    }
}
#[derive(Debug)]
struct Parameter(Option<String>);
impl ToSql for Parameter {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            None => Ok(IsNull::Yes),
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                Ok(IsNull::No)
            }
        }
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }
    to_sql_checked!();
}
struct Raw(Vec<u8>);
impl<'a> FromSql<'a> for Raw {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw.to_vec()))
    }
    fn accepts(_: &Type) -> bool {
        true
    }
}
fn encode_args(types: &[ParameterType], values: &[Value]) -> SqlResult<Vec<Parameter>> {
    if types.len() != values.len() {
        return Err("SQL argument count does not match parameter types".into());
    }
    types
        .iter()
        .zip(values)
        .map(|(t, v)| t.encode(v).map(Parameter))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum RowOrder {
    Unordered,
    Exact,
    Peers(Vec<usize>),
}
impl RowOrder {
    fn description(&self) -> &'static str {
        match self {
            Self::Unordered => "unordered multiset",
            Self::Exact => "exact row order",
            Self::Peers(_) => "ordered peer groups; multiset within equal output keys",
        }
    }
}
fn row_order(code: &str, columns: &[postgres::Column]) -> RowOrder {
    let Ok(statements) = parse_query_sql(code) else {
        return RowOrder::Exact;
    };
    let Some(Statement::Query(q)) = statements.first() else {
        return RowOrder::Unordered;
    };
    fn ordered_query(q: &ast::Query) -> Option<&ast::Query> {
        if q.order_by.is_some() {
            Some(q)
        } else if let SetExpr::Query(inner) = &*q.body {
            ordered_query(inner)
        } else {
            None
        }
    }
    let Some(q) = ordered_query(q) else {
        return RowOrder::Unordered;
    };
    let Some(ast::OrderBy {
        kind: ast::OrderByKind::Expressions(keys),
        ..
    }) = &q.order_by
    else {
        return RowOrder::Exact;
    };
    fn bare(e: &Expr) -> &Expr {
        if let Expr::Nested(inner) = e {
            bare(inner)
        } else {
            e
        }
    }
    let mut indexes = Vec::new();
    for key in keys {
        let expr = bare(&key.expr);
        let mut index = match expr {
            Expr::Identifier(id) => {
                let name = if id.quote_style.is_some() {
                    id.value.clone()
                } else {
                    id.value.to_ascii_lowercase()
                };
                let matches: Vec<_> = columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.name() == name)
                    .map(|(i, _)| i)
                    .collect();
                if matches.len() == 1 {
                    Some(matches[0])
                } else {
                    None
                }
            }
            Expr::Value(v) => {
                if let ast::Value::Number(s, _) = &v.value {
                    s.parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .filter(|i| *i < columns.len())
                } else {
                    None
                }
            }
            _ => None,
        };
        if index.is_none()
            && let SetExpr::Select(select) = &*q.body
        {
            // A wildcard would invalidate positional correspondence with server columns.
            let exprs: Option<Vec<&Expr>> = select
                .projection
                .iter()
                .map(|item| match item {
                    ast::SelectItem::UnnamedExpr(e)
                    | ast::SelectItem::ExprWithAlias { expr: e, .. } => Some(bare(e)),
                    _ => None,
                })
                .collect();
            if let Some(exprs) = exprs {
                index = exprs.iter().position(|e| **e == *expr);
            }
        }
        let Some(index) = index else {
            return RowOrder::Exact;
        };
        // For exotic PostgreSQL sort equivalences we cannot reconstruct peers safely.
        fn supported(t: &Type) -> bool {
            matches!(
                t.oid(),
                16 | 17
                    | 18
                    | 19
                    | 20
                    | 21
                    | 23
                    | 25
                    | 26
                    | 700
                    | 701
                    | 790
                    | 1042
                    | 1043
                    | 1082
                    | 1083
                    | 1114
                    | 1184
                    | 1186
                    | 1266
                    | 1700
                    | 2950
            ) || matches!(t.kind(),postgres::types::Kind::Array(inner) if supported(inner))
        }
        if !supported(columns[index].type_()) {
            return RowOrder::Exact;
        }
        indexes.push(index);
    }
    if indexes.is_empty() {
        RowOrder::Exact
    } else {
        RowOrder::Peers(indexes)
    }
}
fn peer_cell(oid: u32, value: &Option<Vec<u8>>) -> Option<Vec<u8>> {
    let v = value.as_ref()?;
    let normalized = match oid {
        700 if v.len() == 4 => {
            let f = f32::from_be_bytes(v[..].try_into().unwrap());
            (if f == 0. {
                0f32
            } else if f.is_nan() {
                f32::NAN
            } else {
                f
            })
            .to_be_bytes()
            .to_vec()
        }
        701 if v.len() == 8 => {
            let f = f64::from_be_bytes(v[..].try_into().unwrap());
            (if f == 0. {
                0f64
            } else if f.is_nan() {
                f64::NAN
            } else {
                f
            })
            .to_be_bytes()
            .to_vec()
        }
        1042 => v[..v.iter().rposition(|b| *b != b' ').map_or(0, |i| i + 1)].to_vec(),
        1186 if v.len() == 16 => {
            let time = i64::from_be_bytes(v[..8].try_into().unwrap()) as i128;
            let days = i32::from_be_bytes(v[8..12].try_into().unwrap()) as i128;
            let months = i32::from_be_bytes(v[12..].try_into().unwrap()) as i128;
            (time + (days + months * 30) * 86_400_000_000i128)
                .to_be_bytes()
                .to_vec()
        }
        1700 if v.len() >= 8 && v.len().is_multiple_of(2) => {
            let mut weight = i16::from_be_bytes(v[2..4].try_into().unwrap()) as i32;
            let sign = u16::from_be_bytes(v[4..6].try_into().unwrap());
            if sign != 0 && sign != 0x4000 {
                return Some(sign.to_be_bytes().to_vec());
            }
            let mut digits = &v[8..];
            while digits.starts_with(&[0, 0]) {
                digits = &digits[2..];
                weight -= 1;
            }
            while digits.ends_with(&[0, 0]) {
                digits = &digits[..digits.len() - 2];
            }
            if digits.is_empty() {
                vec![0]
            } else {
                let mut key = vec![1];
                key.extend(weight.to_be_bytes());
                key.extend(sign.to_be_bytes());
                key.extend(digits);
                key
            }
        }
        _ if Type::from_oid(oid)
            .is_some_and(|t| matches!(t.kind(), postgres::types::Kind::Array(_))) =>
        {
            // PostgreSQL array comparison includes dimensions/lower bounds, but
            // element peers use their scalar comparator (e.g. numeric scale).
            if v.len() < 12 {
                return Some(v.clone());
            }
            let ndim = u32::from_be_bytes(v[..4].try_into().unwrap()) as usize;
            let element_oid = u32::from_be_bytes(v[8..12].try_into().unwrap());
            let Some(header) = ndim
                .checked_mul(8)
                .and_then(|n| n.checked_add(12))
                .filter(|n| *n <= v.len())
            else {
                return Some(v.clone());
            };
            let mut key = v[..4].to_vec();
            key.extend(&v[8..header]);
            let mut cursor = header;
            while cursor < v.len() {
                if v.len() - cursor < 4 {
                    return Some(v.clone());
                }
                let len = i32::from_be_bytes(v[cursor..cursor + 4].try_into().unwrap());
                cursor += 4;
                if len == -1 {
                    key.push(0);
                } else {
                    let Ok(len) = usize::try_from(len) else {
                        return Some(v.clone());
                    };
                    if len > v.len() - cursor {
                        return Some(v.clone());
                    }
                    let cell =
                        peer_cell(element_oid, &Some(v[cursor..cursor + len].to_vec())).unwrap();
                    cursor += len;
                    key.push(1);
                    key.extend((cell.len() as u64).to_be_bytes());
                    key.extend(cell);
                }
            }
            key
        }
        _ => v.clone(),
    };
    Some(normalized)
}
fn sort_peers(rows: &mut [Vec<Option<Vec<u8>>>], columns: &[(String, u32, i32)], keys: &[usize]) {
    let mut start = 0;
    while start < rows.len() {
        let mut end = start + 1;
        while end < rows.len()
            && keys.iter().all(|i| {
                peer_cell(columns[*i].1, &rows[start][*i])
                    == peer_cell(columns[*i].1, &rows[end][*i])
            })
        {
            end += 1;
        }
        rows[start..end].sort();
        start = end;
    }
}

#[derive(PartialEq, Eq)]
struct Output {
    columns: Vec<(String, u32, i32)>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
    affected: u64,
    state: Vec<[u8; 32]>,
}
fn hash_rows(rows: &mut [Vec<Option<Vec<u8>>>], ordered: bool) -> [u8; 32] {
    if !ordered {
        rows.sort();
    }
    let mut hash = Sha256::new();
    for row in rows {
        hash.update((row.len() as u64).to_be_bytes());
        for col in row {
            match col {
                None => hash.update([0]),
                Some(bytes) => {
                    hash.update([1]);
                    hash.update((bytes.len() as u64).to_be_bytes());
                    hash.update(bytes);
                }
            }
        }
    }
    hash.finalize().into()
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    columns: Vec<(String, u32, i32)>,
    digest: [u8; 32],
    count: usize,
    affected: u64,
    state: Vec<[u8; 32]>,
}
impl Output {
    fn fingerprint(&self, ordering: &RowOrder) -> Fingerprint {
        let mut rows = self.rows.clone();
        if let RowOrder::Peers(keys) = ordering {
            sort_peers(&mut rows, &self.columns, keys);
        }
        Fingerprint {
            digest: hash_rows(&mut rows, !matches!(ordering, RowOrder::Unordered)),
            count: self.rows.len(),
            columns: self.columns.clone(),
            affected: self.affected,
            state: self.state.clone(),
        }
    }
}

// Diagnostics normalize rows with EXACTLY the original's equality policy, then
// identify the first wire/metadata difference. Pretty-printing never decides equality.
fn sql_cell(oid: u32, value: &Option<Vec<u8>>) -> String {
    let Some(v) = value else { return "NULL".into() };
    let scalar = match oid {
        16 if v.len() == 1 => Some((v[0] != 0).to_string()),
        20 if v.len() == 8 => Some(i64::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        21 if v.len() == 2 => Some(i16::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        23 if v.len() == 4 => Some(i32::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        26 if v.len() == 4 => Some(u32::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        700 if v.len() == 4 => Some(f32::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        701 if v.len() == 8 => Some(f64::from_be_bytes(v[..].try_into().unwrap()).to_string()),
        18 | 19 | 25 | 1042 | 1043 => std::str::from_utf8(v)
            .ok()
            .map(|s| serde_json::to_string(s).unwrap()),
        114 => std::str::from_utf8(v).ok().map(str::to_owned),
        3802 if v.first() == Some(&1) => std::str::from_utf8(&v[1..]).ok().map(str::to_owned),
        1700 if v.len() >= 8 && v.len().is_multiple_of(2) => {
            let n = i16::from_be_bytes(v[..2].try_into().unwrap());
            let weight = i16::from_be_bytes(v[2..4].try_into().unwrap()) as i32;
            let sign = u16::from_be_bytes(v[4..6].try_into().unwrap());
            let scale = u16::from_be_bytes(v[6..8].try_into().unwrap()) as usize;
            if sign == 0xc000 {
                Some("NaN".into())
            } else if sign == 0xd000 {
                Some("Infinity".into())
            } else if sign == 0xf000 {
                Some("-Infinity".into())
            } else if n >= 0
                && v.len() == 8 + n as usize * 2
                && scale <= 16383
                && weight.abs() < 16384
            {
                let digit = |pos: i32| {
                    let i = weight - pos;
                    if i >= 0 && i < (n as i32) {
                        u16::from_be_bytes(
                            v[8 + i as usize * 2..10 + i as usize * 2]
                                .try_into()
                                .unwrap(),
                        )
                    } else {
                        0
                    }
                };
                let mut text = if sign == 0x4000 {
                    "-".to_owned()
                } else {
                    String::new()
                };
                if weight < 0 {
                    text.push('0')
                } else {
                    for pos in (0..=weight).rev() {
                        if pos == weight {
                            text.push_str(&digit(pos).to_string())
                        } else {
                            text.push_str(&format!("{:04}", digit(pos)))
                        }
                    }
                }
                if scale > 0 {
                    text.push('.');
                    let mut fraction = String::new();
                    for i in 1..=scale.div_ceil(4) {
                        fraction.push_str(&format!("{:04}", digit(-(i as i32))))
                    }
                    text.push_str(&fraction[..scale]);
                }
                Some(text)
            } else {
                None
            }
        }
        1114 | 1184 if v.len() == 8 => {
            let micros = i64::from_be_bytes(v[..].try_into().unwrap());
            let unix = 946_684_800_000_000_i64.checked_add(micros);
            unix.and_then(|u| {
                chrono::DateTime::from_timestamp(
                    u.div_euclid(1000000),
                    u.rem_euclid(1000000) as u32 * 1000,
                )
            })
            .map(|d| serde_json::to_string(&d.to_rfc3339()).unwrap())
        }
        _ => None,
    };
    scalar
        .unwrap_or_else(|| {
            format!(
                "binary(oid={oid},hex={})",
                v.iter()
                    .take(80)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
        })
        .chars()
        .take(200)
        .collect()
}
fn output_difference(expected: &Output, actual: &Output, ordering: &RowOrder) -> String {
    let diff = |path: String, e: String, a: String| {
        crate::diagnostics::bounded(&format!(
            "{}: expected {}, actual {}",
            crate::diagnostics::path(&path),
            e.chars().take(200).collect::<String>(),
            a.chars().take(200).collect::<String>()
        ))
    };
    for i in 0..expected.columns.len().max(actual.columns.len()) {
        if expected.columns.get(i) != actual.columns.get(i) {
            return diff(
                format!("$.columns[{i}]"),
                format!("{:?}", expected.columns.get(i)),
                format!("{:?}", actual.columns.get(i)),
            );
        }
    }
    let normalize = |o: &Output| {
        let mut rows = o.rows.clone();
        match ordering {
            RowOrder::Unordered => rows.sort(),
            RowOrder::Exact => (),
            RowOrder::Peers(keys) => sort_peers(&mut rows, &o.columns, keys),
        }
        rows
    };
    let e = normalize(expected);
    let a = normalize(actual);
    for i in 0..e.len().max(a.len()) {
        let (Some(er), Some(ar)) = (e.get(i), a.get(i)) else {
            return diff(
                format!("$.rows[{i}]"),
                if e.get(i).is_some() {
                    "<row>"
                } else {
                    "<missing>"
                }
                .into(),
                if a.get(i).is_some() {
                    "<row>"
                } else {
                    "<missing>"
                }
                .into(),
            );
        };
        for (j, (ev, av)) in er.iter().zip(ar).enumerate() {
            if ev != av {
                let (name, oid, _) = &expected.columns[j];
                let field = if identifier(name) {
                    format!(".{name}")
                } else {
                    format!("[{}]", serde_json::to_string(name).unwrap())
                };
                return diff(
                    format!("$.rows[{i}]{field}"),
                    sql_cell(*oid, ev),
                    sql_cell(*oid, av),
                );
            }
        }
    }
    if expected.affected != actual.affected {
        return diff(
            "$.affected".into(),
            expected.affected.to_string(),
            actual.affected.to_string(),
        );
    }
    for (i, (e, a)) in expected.state.iter().zip(&actual.state).enumerate() {
        if e != a {
            return diff(
                format!("$.state[{i}]"),
                "<table digest>".into(),
                "<different table digest>".into(),
            );
        }
    }
    "$: outputs differ (diagnostic rerun no longer reproduces the mismatch)".into()
}
fn collect(iter: &mut postgres::RowIter<'_>) -> SqlResult<Vec<Vec<Option<Vec<u8>>>>> {
    let mut rows = Vec::new();
    let mut bytes = 0;
    while let Some(row) = iter.next().map_err(pg_error)? {
        if rows.len() >= MAX_ROWS {
            return Err("SQL result exceeds 200000 rows".into());
        }
        let mut r = Vec::new();
        for i in 0..row.len() {
            let value = row
                .try_get::<_, Option<Raw>>(i)
                .map_err(pg_error)?
                .map(|r| r.0);
            bytes += value.as_ref().map_or(1, Vec::len);
            if bytes > MAX_BYTES {
                return Err("SQL result exceeds 32 MiB".into());
            }
            r.push(value);
        }
        rows.push(r);
    }
    Ok(rows)
}

#[derive(Serialize)]
pub struct SqlDetails {
    pub template: String,
    pub scratch_cleaned: bool,
    pub ordered: bool,
    pub ordering_policy: String,
    pub order_note: Option<String>,
    pub writing: bool,
    pub statement_timeout_ms: u64,
    pub lock_timeout_ms: u64,
    pub idle_in_transaction_session_timeout_ms: u64,
    pub seed: u32,
    pub calibrated_iterations_per_size: Vec<usize>,
    pub target_sample_us: u64,
    pub total_wall_ms: f64,
    pub explain_original: Vec<String>,
    pub explain_winner: Vec<String>,
}

impl SqlDetails {
    fn new(pg: &PostgresOptions, mode: Mode, seed: u32, ordered: bool) -> Self {
        Self {
            template: pg.template.clone(),
            scratch_cleaned: false,
            ordered,
            ordering_policy: String::new(),
            order_note: None,
            writing: pg.writing,
            statement_timeout_ms: pg.statement_timeout_ms,
            lock_timeout_ms: 100,
            idle_in_transaction_session_timeout_ms: 2000,
            seed,
            calibrated_iterations_per_size: vec![1; pg.scales.len()],
            target_sample_us: if matches!(mode, Mode::Quick) {
                2_000
            } else {
                20_000
            },
            total_wall_ms: 0.,
            explain_original: vec![],
            explain_winner: vec![],
        }
    }
}

fn verify_tables(
    client: &mut Client,
    tables: &BTreeSet<String>,
    writing: bool,
    write_tables: &BTreeSet<String>,
) -> SqlResult<()> {
    for table in tables {
        let row=client.query_opt("SELECT c.relkind::text,c.relrowsecurity,c.relhasrules, EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid=c.oid AND NOT tgisinternal), EXISTS(SELECT 1 FROM pg_inherits WHERE inhparent=c.oid OR inhrelid=c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname=$1", &[table]).map_err(pg_error)?.ok_or_else(||format!("table public.{table} does not exist"))?;
        if row.get::<_, String>(0) != "r"
            || row.get::<_, bool>(1)
            || row.get::<_, bool>(2)
            || row.get::<_, bool>(3)
            || row.get::<_, bool>(4)
        {
            return Err(format!(
                "public.{table}: only ordinary tables without inheritance/RLS/rules/user triggers are supported"
            ));
        }
        let unsafe_columns:i64=client.query_one("SELECT count(*) FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid JOIN pg_namespace n ON n.oid=t.typnamespace WHERE a.attrelid=('public.' || $1)::regclass AND a.attnum>0 AND NOT a.attisdropped AND (n.nspname<>'pg_catalog' OR a.attgenerated<>'' OR ($2 AND (a.atthasdef OR a.attidentity<>'')))",&[table,&writing]).map_err(pg_error)?.get(0);
        if unsafe_columns > 0 {
            return Err(format!(
                "public.{table}: custom/generated columns or writing defaults/identity unsupported"
            ));
        }
        if writing {
            let hazards:i64=client.query_one("SELECT (SELECT count(*) FROM pg_trigger WHERE tgrelid=('public.' || $1)::regclass) + (SELECT count(*) FROM pg_constraint WHERE conrelid=('public.' || $1)::regclass AND contype NOT IN ('p','u','n')) + (SELECT count(*) FROM pg_index WHERE indrelid=('public.' || $1)::regclass AND (indexprs IS NOT NULL OR indpred IS NOT NULL))", &[table]).map_err(pg_error)?.get(0);
            if hazards > 0 {
                return Err(format!(
                    "public.{table}: writes with triggers/FKs/checks/expression indexes unsupported"
                ));
            }
        }
        let nonempty = client
            .query_one(
                &format!("SELECT EXISTS(SELECT 1 FROM public.{})", quote(table)),
                &[],
            )
            .map_err(pg_error)?
            .get::<_, bool>(0);
        if !nonempty && !write_tables.contains(table) {
            return Err(format!(
                "public.{table} is empty; timing empty tables is meaningless"
            ));
        }
    }
    Ok(())
}
fn run_call(
    client: &mut Client,
    stmt: &Prepared,
    args: &[Parameter],
    pg: &PostgresOptions,
    tables: &BTreeSet<String>,
    deadline: Instant,
    event: (&'static str, &[u64]),
) -> SqlResult<(Output, f64)> {
    check_interrupted().map_err(|e| e.to_string())?;
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    if remaining == 0 {
        return Err("SQL wall budget exhausted".into());
    }
    let timeout = pg.statement_timeout_ms.min(remaining);
    let mut tx = client.transaction().map_err(pg_error)?;
    let result = (|| {
        if !pg.writing {
            tx.batch_execute("SET TRANSACTION READ ONLY")
                .map_err(pg_error)?;
        }
        tx.batch_execute(&format!("SET LOCAL statement_timeout='{timeout}ms'; SET LOCAL lock_timeout='100ms'; SET LOCAL idle_in_transaction_session_timeout='2000ms'; SET LOCAL search_path=pg_catalog,public; SET LOCAL timezone='UTC'; SET LOCAL work_mem='16MB'")).map_err(pg_error)?;
        let columns = stmt
            .columns()
            .iter()
            .map(|c| (c.name().to_owned(), c.type_().oid(), c.type_modifier()))
            .collect();
        let bound = if stmt.packed {
            packed_args(args)
        } else {
            vec![]
        };
        let args = if stmt.packed { &bound } else { args };
        let refs: Vec<&(dyn ToSql + Sync)> = args.iter().map(|p| p as _).collect();
        if let Some(trace) = &stmt.trace {
            // Record actual query dispatch, not a scheduler's planned call.
            trace.record(event.0, event.1);
        }
        let start = Instant::now();
        let mut iter = tx.query_raw(&stmt.inner, refs).map_err(pg_error)?;
        let rows = collect(&mut iter)?;
        let affected = iter.rows_affected().unwrap_or(rows.len() as u64);
        drop(iter);
        let elapsed = start.elapsed().as_secs_f64() * 1e6;
        // State equality is essential for writing queries; RETURNING alone is insufficient.
        let mut state = Vec::new();
        if pg.writing {
            for table in tables {
                let mut iter = tx
                    .query_raw(
                        &format!("SELECT * FROM public.{}", quote(table)),
                        std::iter::empty::<&(dyn ToSql + Sync)>(),
                    )
                    .map_err(pg_error)?;
                let mut rows = collect(&mut iter)?;
                state.push(hash_rows(&mut rows, false));
            }
        }
        Ok((
            Output {
                columns,
                rows,
                affected,
                state,
            },
            elapsed,
        ))
    })();
    // Explicit rollback on every path; connection drop is the final backstop.
    tx.rollback().map_err(pg_error)?;
    result
}
fn explain(
    client: &mut Client,
    code: &str,
    args: &[Parameter],
    pg: &PostgresOptions,
    packed: bool,
) -> SqlResult<Vec<String>> {
    let types = variant_types(pg, packed);
    let bound = if packed { packed_args(args) } else { vec![] };
    let args = if packed { &bound } else { args };
    let statement = client
        .prepare_typed(&format!("EXPLAIN (ANALYZE, BUFFERS) {code}"), &types?)
        .map_err(pg_error)?;
    let mut tx = client.transaction().map_err(pg_error)?;
    let result = (|| {
        if !pg.writing {
            tx.batch_execute("SET TRANSACTION READ ONLY")
                .map_err(pg_error)?;
        }
        tx.batch_execute(&format!("SET LOCAL statement_timeout='{}ms'; SET LOCAL lock_timeout='100ms'; SET LOCAL idle_in_transaction_session_timeout='2000ms'",pg.statement_timeout_ms)).map_err(pg_error)?;
        let refs: Vec<&(dyn ToSql + Sync)> = args.iter().map(|p| p as _).collect();
        tx.query(&statement, &refs)
            .map_err(pg_error)
            .map(|rows| rows.into_iter().map(|r| r.get(0)).collect())
    })();
    tx.rollback().map_err(pg_error)?;
    result
}

fn batch_args(
    pg: &PostgresOptions,
    scale: usize,
    batch: u64,
    call: usize,
    seed: u32,
) -> SqlResult<Vec<Parameter>> {
    if let Some(cases) = &pg.active_workload {
        let index = ((batch % cases.len() as u64) as usize + call % cases.len()) % cases.len();
        return encode_args(&pg.parameters, &cases[index]);
    }
    let s = &pg.scales[scale];
    let mut args = s.args.clone();
    for (i, (value, jitter)) in args.iter_mut().zip(&s.jitter).enumerate() {
        if *jitter > 0 {
            let mut x = (seed as u64)
                ^ batch.wrapping_mul(0x9e3779b97f4a7c15)
                ^ (call as u64).wrapping_mul(0xd1b54a32d192ed03)
                ^ (i as u64 * 7919);
            x ^= x >> 30;
            x = x.wrapping_mul(0xbf58476d1ce4e5b9);
            x ^= x >> 27;
            let delta = (x % (*jitter as u64 + 1)) as i64;
            *value = pg.parameters[i].jitter(value, delta)?;
        }
    }
    encode_args(&pg.parameters, &args)
}

pub fn evaluate<'a>(
    parsed: &'a ParsedManifest,
    mode: Mode,
    url: Option<&str>,
    options: RunOptions,
) -> Result<Report<'a>, Error> {
    evaluate_cached(parsed, mode, url, options, None)
}
pub fn evaluate_cached<'a>(
    parsed: &'a ParsedManifest,
    mode: Mode,
    url: Option<&str>,
    options: RunOptions,
    context: Option<&crate::cache::Context<'_>>,
) -> Result<Report<'a>, Error> {
    let start = context.map_or_else(Instant::now, |c| c.start);
    let deadline = context.map_or_else(
        || start + Duration::from_secs(if matches!(mode, Mode::Quick) { 8 } else { 60 }),
        |c| c.deadline(mode),
    );
    let pg = parsed
        .manifest
        .postgres
        .as_ref()
        .ok_or_else(|| Error::invalid("SQL requires a postgres section"))?;
    let url = url.ok_or_else(|| {
        Error::new(
            ExitCode::Usage,
            "SQL requires --pg-url pointing at a caller-supplied server maintenance database",
        )
    })?;
    if parsed.manifest.candidates.len() > 16 {
        return Err(Error::new(
            ExitCode::Unsupported,
            "at most 16 SQL candidates",
        ));
    }
    let codes: Vec<_> = std::iter::once(parsed.manifest.original.code.as_str())
        .chain(parsed.manifest.candidates.iter().map(|c| c.code.as_str()))
        .collect();
    let checked: SqlResult<Vec<_>> = codes
        .iter()
        .map(|c| check_sql_with_parameters(c, pg.writing, &pg.parameters))
        .collect();
    let checked = checked.map_err(|s| Error::new(ExitCode::Unsupported, s))?;
    install_interrupts()?;
    check_interrupted()?;
    let mut scratch = match Scratch::create(
        config_with_options(url, options)?,
        &pg.template,
        Some(deadline),
    ) {
        Err(_) if matches!(mode, Mode::Quick) && Instant::now() >= deadline => {
            return Ok(Report::budget_reached(
                parsed,
                mode,
                "PostgreSQL setup incomplete",
            ));
        }
        result => result?,
    };
    if options.progress {
        eprintln!("snail: postgres scratch ready: {}", scratch.name);
    }
    let result = (|| {
        let mut client = scratch
            .config
            .connect(NoTls)
            .map_err(|e| runtime(pg_error(e)))?;
        let _cancel = CancelTarget::set(&client);
        let budget_cancel = BudgetCancel::new(&client, Some(deadline));
        check_interrupted()?;
        client.batch_execute(&format!("SET statement_timeout='{}ms'; SET lock_timeout='100ms'; SET idle_in_transaction_session_timeout='2000ms'; SET search_path=pg_catalog,public; SET timezone='UTC'; SET standard_conforming_strings=on; SET datestyle='ISO, YMD'; SET lc_time='C'",pg.statement_timeout_ms)).map_err(|e|runtime(pg_error(e)))?;
        let tables: BTreeSet<_> = checked
            .iter()
            .flat_map(|c| c.tables.iter().cloned())
            .collect();
        // Trusted template must contain only ordinary built-in data. No user routines,
        // casts/operators, views, foreign tables, rules or triggers as hidden execution.
        let unsafe_objects:i64=client.query_one("SELECT (SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace WHERE n.nspname='public' AND t.typtype NOT IN ('c') AND t.typelem=0) + (SELECT count(*) FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema'))",&[]).map_err(|e|runtime(pg_error(e)))?.get(0);
        if unsafe_objects > 0 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "template contains custom types/operators",
            ));
        }
        let custom:i64=client.query_one("SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema')",&[]).map_err(|e|runtime(pg_error(e)))?.get(0);
        if custom > 0 {
            return Err(Error::new(
                ExitCode::Unsupported,
                "template contains user/extension routines; only built-in data templates are supported",
            ));
        }
        let write_tables = checked
            .iter()
            .flat_map(|c| c.write_tables.iter().cloned())
            .collect();
        verify_tables(&mut client, &tables, pg.writing, &write_tables)
            .map_err(|s| Error::new(ExitCode::Unsupported, s))?;
        client
            .batch_execute("SET statement_timeout='2000ms'; ANALYZE")
            .map_err(|e| runtime(pg_error(e)))?;
        let mut report = Report::step1(parsed, mode);
        report.runtime_versions.detected_postgres = Some(
            client
                .query_one("SHOW server_version", &[])
                .map_err(|e| runtime(pg_error(e)))?
                .get(0),
        );
        report.runtime_versions.status = "detected; requested versions are advisory";
        // Fingerprint schema, indexes and all referenced data outside the timer.
        // Hashes only leave this process; neither rows nor URL enter the cache.
        let fingerprint = if context.is_some_and(|c| !c.options.disabled) {
            (|| -> Result<String, Error> {
        let mut fingerprint = Sha256::new();
        fingerprint.update(url.as_bytes());
        for row in client.query("SELECT table_name,column_name,data_type,udt_name,is_nullable,column_default FROM information_schema.columns WHERE table_schema='public' ORDER BY table_name,ordinal_position", &[]).map_err(|e|runtime(pg_error(e)))? {
            for i in 0..6 { fingerprint.update(format!("{:?}",row.get::<_,Option<String>>(i)).as_bytes()); }
        }
        for row in client
            .query(
                "SELECT indexdef FROM pg_indexes WHERE schemaname='public' ORDER BY indexname",
                &[],
            )
            .map_err(|e| runtime(pg_error(e)))?
        {
            fingerprint.update(row.get::<_, String>(0).as_bytes());
        }
        for table in &tables {
            let mut iter = client
                .query_raw(
                    &format!("SELECT * FROM public.{}", quote(table)),
                    std::iter::empty::<&(dyn ToSql + Sync)>(),
                )
                .map_err(|e| runtime(pg_error(e)))?;
            let mut rows = collect(&mut iter).map_err(runtime)?;
            fingerprint.update(table.as_bytes());
            fingerprint.update(hash_rows(&mut rows, false));
        }
        Ok(format!("{:x}", fingerprint.finalize()))
            })().ok()
        } else {
            None
        };
        let cache = crate::cache::Session::new(
            context.filter(|_| fingerprint.is_some()),
            parsed,
            report
                .runtime_versions
                .detected_postgres
                .as_deref()
                .unwrap(),
            fingerprint.as_deref(),
            mode,
        );
        report.postgres = Some(SqlDetails::new(
            pg,
            mode,
            parsed.generation_seed,
            checked[0].ordered,
        ));
        evaluate_queries(
            &mut client,
            parsed,
            mode,
            pg,
            &codes,
            &tables,
            &mut report,
            start,
            deadline,
            &cache,
            Instant::now,
        )?;
        report.refresh_timing_sources(&cache);
        cache.store(&report);
        drop(budget_cancel);
        drop(client);
        Ok(report)
    })();
    scratch.cleanup()?;
    check_interrupted()?;
    let mut report = match result {
        Err(_) if matches!(mode, Mode::Quick) && Instant::now() >= deadline => {
            let mut report = Report::step1(parsed, mode);
            report.quick_budget_reached = true;
            report.decision = selection::Decision::original(
                "quick budget reached: setup/correctness incomplete; original retained",
            );
            report
        }
        result => result?,
    };
    for c in &mut report.candidates {
        if c.not_selected_reason.is_none() && c.id != report.decision.winner {
            c.not_selected_reason = Some(
                c.reason
                    .clone()
                    .or_else(|| c.selection_ineligible_reason.map(str::to_owned))
                    .unwrap_or_else(|| report.decision.reason.clone()),
            );
            if c.status.starts_with("not evaluated") {
                c.status = "not evaluated";
            }
        }
    }
    if let Some(details) = &mut report.postgres {
        details.scratch_cleaned = true;
        details.total_wall_ms = start.elapsed().as_secs_f64() * 1000.;
    }
    Ok(report)
}

fn measurements<'r>(report: &'r mut Report<'_>, index: usize) -> &'r mut Measurements {
    if index == 0 {
        &mut report.original_measurements
    } else {
        &mut report.candidates[index - 1].measurements
    }
}
fn fail_variant(report: &mut Report<'_>, index: usize, reason: String) {
    measurements(report, index)
        .edge_cases_failed
        .push(reason.clone());
    if index > 0 {
        let c = &mut report.candidates[index - 1];
        c.status = "failed";
        c.reason = Some(reason);
    }
}

// Confirmation errors are correctness/execution failures, regardless of the
// sampling clock. Only explicit BatchFailure::Budget is a budget outcome.
fn record_confirmation_failure(
    report: &mut Report<'_>,
    active: &mut [bool],
    finalist: usize,
    failed: usize,
    reason: String,
    iterations: &[usize],
) {
    let mut confirmation = crate::report::CacheConfirmation::incomplete(reason.clone());
    confirmation.calibrated_iterations_per_size = iterations.to_vec();
    report.candidates[finalist - 1]
        .measurements
        .cache_confirmation = Some(confirmation);
    active[failed] = false;
    fail_variant(report, failed, reason);
}

fn prepare_timing_statement(
    client: &mut Client,
    code: &str,
    types: &[Type],
    packed: bool,
    deadline: Instant,
    actor: (&'static str, Option<usize>, usize),
) -> SqlResult<Prepared> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if remaining == 0 {
        return Err("SQL wall budget exhausted before prepare".into());
    }
    client
        .batch_execute(&format!(
            "SET statement_timeout='{}ms'",
            remaining.min(2000)
        ))
        .map_err(pg_error)?;
    let inner = client.prepare_typed(code, types).map_err(pg_error)?;
    Ok(Prepared {
        inner,
        packed,
        trace: crate::timing_trace::actor(actor.0, actor.1, actor.2),
    })
}

fn surviving_check_wall(walls: &[Duration], active: &[bool]) -> Duration {
    walls
        .iter()
        .zip(active)
        .filter(|(_, active)| **active)
        .fold(Duration::ZERO, |sum, (wall, _)| sum.saturating_add(*wall))
}

fn sql_sampling_deadline(
    deadline: Instant,
    start: Instant,
    check_wall: Duration,
    explain_reserve: Duration,
) -> Instant {
    deadline
        .checked_sub(check_wall.mul_f64(1.5).saturating_add(explain_reserve))
        .unwrap_or(start)
}

struct PrimaryBatchWall {
    oracle: Duration,
    variants: Vec<Duration>,
}
fn projected_primary_round(walls: &[PrimaryBatchWall], active: &[bool]) -> Duration {
    // Each observation is a whole calibrated batch. Slots that were not
    // sampled (including cache hits) are zero. Drop failed slots across sizes.
    walls.iter().fold(Duration::ZERO, |sum, batch| {
        sum.saturating_add(batch.oracle)
            .saturating_add(surviving_check_wall(&batch.variants, active))
    })
}

fn describe_primary_projection(
    report: &mut Report<'_>,
    elapsed_setup: Duration,
    postcheck_wall: Duration,
    round: Duration,
) {
    // Informational only: setup plus a complete lap fits within PG's 60 s
    // wall cap. Even pricing eight full laps cannot hit the generic 600 s
    // refusal. (The postcheck allowance is itself at most one setup.) The
    // sampling deadline, not a second measurement lap, governs PG sampling.
    report.describe_runtime_estimate(elapsed_setup.saturating_add(postcheck_wall), round, false);
}

enum BatchFailure {
    Budget,
    Execution(String),
    Mismatch(usize, Box<Output>),
}

struct CheckedBatch {
    scale: usize,
    ordinal: u64,
    args: Vec<Vec<Parameter>>,
    expected: Vec<Fingerprint>,
}
impl CheckedBatch {
    fn coordinates(&self, call: usize) -> [u64; 3] {
        [self.scale as u64, self.ordinal, call as u64]
    }
}

// Keep at most one small result per input set, and never run
// the diagnostic until all competing measurements and mandatory checks finish.
struct DeferredMismatch {
    index: usize,
    phase: &'static str,
    coordinates: [u64; 3],
    expected: Fingerprint,
    actual: Box<Output>,
}

fn small_diagnostic_output(output: &Output) -> bool {
    // Detail normalization may sort and clone wire rows. Give that optional
    // CPU work its own tighter bounds too, not the normal result limits.
    if output.rows.len() > 512 || output.columns.len() > 64 {
        return false;
    }
    let mut bytes = 0;
    for cell in output.rows.iter().flatten().flatten() {
        bytes += cell.len();
        if bytes > 256 * 1024 {
            return false;
        }
    }
    true
}

fn mismatch_diagnostic_deadline(now: Instant, evaluation_deadline: Instant) -> Option<Instant> {
    const DIAGNOSTIC_BUDGET: Duration = Duration::from_millis(100);
    // Don't use the last part of a deadline that may be shared with later
    // workload sets. The extra reserve is not part of the diagnostic's budget.
    (evaluation_deadline.saturating_duration_since(now) >= DIAGNOSTIC_BUDGET * 2)
        .then(|| now + DIAGNOSTIC_BUDGET)
}

fn batch_failure_reason(
    error: BatchFailure,
    batch: &CheckedBatch,
    index: usize,
    phase: &'static str,
    deferred: &mut Option<DeferredMismatch>,
) -> String {
    match error {
        BatchFailure::Execution(reason) => reason,
        BatchFailure::Mismatch(call, actual) => {
            if deferred.is_none() && small_diagnostic_output(&actual) {
                *deferred = Some(DeferredMismatch {
                    index,
                    phase,
                    coordinates: batch.coordinates(call),
                    expected: batch.expected[call].clone(),
                    actual,
                });
            }
            format!("{phase} output mismatch")
        }
        BatchFailure::Budget => unreachable!(),
    }
}

struct TimingCalls<'a> {
    pg: &'a PostgresOptions,
    tables: &'a BTreeSet<String>,
    ordering: &'a RowOrder,
    seed: u32,
}
impl TimingCalls<'_> {
    fn call(
        &self,
        client: &mut Client,
        statement: &Prepared,
        args: &[Parameter],
        deadline: Instant,
        event: (&'static str, &[u64]),
    ) -> SqlResult<(Output, f64)> {
        run_call(
            client,
            statement,
            args,
            self.pg,
            self.tables,
            deadline,
            event,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn checked_batch(
        &self,
        client: &mut Client,
        oracle: &Prepared,
        scale: usize,
        ordinal: u64,
        count: usize,
        phase: &'static str,
        soft_deadline: Instant,
        hard_deadline: Instant,
    ) -> Result<CheckedBatch, BatchFailure> {
        let args = (0..count)
            .map(|call| batch_args(self.pg, scale, ordinal, call, self.seed))
            .collect::<SqlResult<_>>()
            .map_err(BatchFailure::Execution)?;
        let mut batch = CheckedBatch {
            scale,
            ordinal,
            args,
            expected: Vec::with_capacity(count),
        };
        for (call, args) in batch.args.iter().enumerate() {
            if Instant::now() >= soft_deadline {
                return Err(BatchFailure::Budget);
            }
            let (output, _) = self
                .call(
                    client,
                    oracle,
                    args,
                    hard_deadline,
                    (phase, &batch.coordinates(call)),
                )
                .map_err(BatchFailure::Execution)?;
            batch.expected.push(output.fingerprint(self.ordering));
        }
        Ok(batch)
    }

    #[allow(clippy::too_many_arguments)]
    fn measure_batch(
        &self,
        client: &mut Client,
        statement: &Prepared,
        batch: &CheckedBatch,
        phase: &'static str,
        soft_deadline: Instant,
        hard_deadline: Instant,
        checked: &mut u64,
    ) -> Result<f64, BatchFailure> {
        let mut total = 0.;
        for (call, (args, expected)) in batch.args.iter().zip(&batch.expected).enumerate() {
            if Instant::now() >= soft_deadline {
                return Err(BatchFailure::Budget);
            }
            let (output, elapsed) = self
                .call(
                    client,
                    statement,
                    args,
                    hard_deadline,
                    (phase, &batch.coordinates(call)),
                )
                .map_err(BatchFailure::Execution)?;
            if output.fingerprint(self.ordering) != *expected {
                return Err(BatchFailure::Mismatch(call, Box::new(output)));
            }
            *checked += 1;
            total += elapsed;
        }
        Ok(total / batch.args.len() as f64)
    }

    fn check_confirmation_pair(
        &self,
        client: &mut Client,
        pair: [&Prepared; 2],
        cases: &[Vec<Parameter>],
        deadline: Instant,
        phase: &'static str,
        index: usize,
    ) -> Result<(), (usize, String)> {
        for (case, args) in cases.iter().enumerate() {
            let event = (phase, [case as u64]);
            let (base, _) = self
                .call(client, pair[0], args, deadline, (event.0, &event.1))
                .map_err(|e| (0, e))?;
            let (rewrite, _) = self
                .call(client, pair[1], args, deadline, (event.0, &event.1))
                .map_err(|e| (index, e))?;
            if rewrite.fingerprint(self.ordering) != base.fingerprint(self.ordering) {
                let detail = output_difference(&base, &rewrite, self.ordering);
                return Err((index, format!("cache confirmation {phase}: {detail}")));
            }
        }
        Ok(())
    }

    fn mismatch_detail(
        &self,
        client: &mut Client,
        original: (&str, &[Type]),
        mismatch: &DeferredMismatch,
        deadline: Instant,
    ) -> SqlResult<String> {
        let _budget = BudgetCancel::new(client, Some(deadline));
        let [scale, ordinal, call] = mismatch.coordinates;
        let args = batch_args(self.pg, scale as usize, ordinal, call as usize, self.seed)?;
        let diagnostic = prepare_timing_statement(
            client,
            original.0,
            original.1,
            false,
            deadline,
            ("diagnostic", None, 0),
        )?;
        let (base, _) = self.call(
            client,
            &diagnostic,
            &args,
            deadline,
            (mismatch.phase, &mismatch.coordinates),
        )?;
        if !small_diagnostic_output(&base) {
            return Err("diagnostic result too large".into());
        }
        if base.fingerprint(self.ordering) != mismatch.expected {
            return Err("diagnostic original differed from the timed oracle".into());
        }
        if Instant::now() >= deadline {
            return Err("diagnostic budget reached".into());
        }
        Ok(output_difference(&base, &mismatch.actual, self.ordering))
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_queries(
    client: &mut Client,
    parsed: &ParsedManifest,
    mode: Mode,
    pg: &PostgresOptions,
    codes: &[&str],
    tables: &BTreeSet<String>,
    report: &mut Report<'_>,
    start: Instant,
    deadline: Instant,
    cache: &crate::cache::Session,
    primary_admission_now: impl Fn() -> Instant,
) -> Result<(), Error> {
    let types: Vec<_> = pg
        .parameters
        .iter()
        .map(|p| p.pg_type(0).unwrap())
        .collect();
    for (candidate, code) in report.candidates.iter_mut().zip(&codes[1..]) {
        if *code == codes[0] && candidate.parameter_binding.is_none() {
            candidate.selection_ineligible_reason =
                Some("not selected: query text and parameter binding are identical to original");
        }
    }
    let mut statements = Vec::new();
    for (i, code) in codes.iter().enumerate() {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if remaining == 0 {
            fail_variant(report, i, "wall budget exhausted before prepare".into());
            statements.push(None);
            continue;
        }
        client
            .batch_execute(&format!(
                "SET statement_timeout='{}ms'",
                remaining.min(2000)
            ))
            .map_err(|e| runtime(pg_error(e)))?;
        if i > 0 && parsed.manifest.candidates[i - 1].id == "kf:offset-keyset" {
            let mut valid = true;
            for key in &parsed.manifest.known_fixes.unique_keys {
                let exists=client.query_one("SELECT EXISTS (SELECT 1 FROM pg_index i JOIN pg_attribute a ON a.attrelid=i.indrelid AND a.attnum=i.indkey[0] JOIN pg_opclass opc ON opc.oid=i.indclass[0] JOIN pg_am am ON am.oid=opc.opcmethod WHERE i.indrelid=to_regclass('public.' || $1) AND i.indisunique AND i.indisvalid AND i.indnkeyatts=1 AND i.indpred IS NULL AND i.indexprs IS NULL AND a.attname=$2 AND a.attnotnull AND opc.opcdefault AND am.amname='btree' AND i.indcollation[0]=a.attcollation)", &[&key.table,&key.column]).map_err(|e|runtime(pg_error(e)))?.get::<_,bool>(0);
                valid &= exists;
            }
            if !valid {
                fail_variant(report,i,"declared unique NOT NULL key is not backed by a valid single-column constraint/index".into());
                statements.push(None);
                continue;
            }
        }
        // Only internally generated metadata can authorize this rule. Check the
        // actual clone schema before preparing or measuring the row comparison.
        if let Some(preconditions) = i
            .checked_sub(1)
            .and_then(|index| parsed.manifest.candidates[index].sql_keyset.as_ref())
        {
            let mut missing = Vec::new();
            for column in &preconditions.columns {
                let not_null: bool = client.query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass($1) AND attname=$2 AND attnotnull AND NOT attisdropped)",
                    &[&preconditions.table, column],
                ).map_err(|e| runtime(pg_error(e)))?.get(0);
                if !not_null {
                    missing.push(column.as_str());
                }
            }
            if !missing.is_empty() {
                let reason = format!(
                    "skipped: template schema must declare NOT NULL for keyset columns: {}",
                    missing.join(", ")
                );
                let candidate = &mut report.candidates[i - 1];
                candidate.status = "skipped";
                candidate.reason = Some(reason.clone());
                candidate.not_selected_reason = Some(reason.clone());
                if let Some(rule) = report
                    .known_fixes
                    .iter_mut()
                    .find(|r| r.rule == "keyset-row-compare")
                {
                    rule.status = "skipped";
                    rule.reason = reason;
                    rule.candidate_id = None;
                }
                statements.push(None);
                continue;
            }
            if let Some(rule) = report
                .known_fixes
                .iter_mut()
                .find(|r| r.rule == "keyset-row-compare")
            {
                rule.status = "applied";
                rule.reason =
                    "template NOT NULL preconditions verified; must pass ordinary candidate checks"
                        .into();
                rule.candidate_id = Some(parsed.manifest.candidates[i - 1].id.clone());
            }
        }
        let packed = i > 0 && parsed.manifest.candidates[i - 1].sql_pack;
        let types = if packed {
            variant_types(pg, true).map_err(Error::invalid)?
        } else {
            types.clone()
        };
        match client.prepare_typed(code, &types) {
            Ok(inner) => statements.push(Some(Prepared {
                inner,
                packed,
                trace: crate::timing_trace::actor("primary", None, i),
            })),
            Err(e) => {
                fail_variant(report, i, pg_error(e));
                if i == 0 {
                    report.decision = selection::Decision::original("baseline_execution_failed");
                    return Ok(());
                }
                statements.push(None);
            }
        }
    }
    let mut cases: Vec<Vec<Parameter>> = parsed
        .manifest
        .inputs
        .cases
        .iter()
        .map(|c| encode_args(&pg.parameters, &c.args).unwrap())
        .collect();
    // Independently indexed parameter edges include NULL and DST boundaries.
    for n in 0..12 {
        cases.push(
            encode_args(
                &pg.parameters,
                &pg.parameters
                    .iter()
                    .enumerate()
                    .map(|(i, t)| t.edge(n * 31 + i * 7))
                    .collect::<Vec<_>>(),
            )
            .map_err(Error::invalid)?,
        );
    }
    for scale in 0..pg.scales.len() {
        cases.push(batch_args(pg, scale, 0, 0, parsed.generation_seed).map_err(Error::invalid)?);
    }
    for (index, t) in pg.parameters.iter().enumerate() {
        for value in t.array_boundaries() {
            let mut args = pg.scales[0].args.clone();
            args[index] = value;
            cases.push(encode_args(&pg.parameters, &args).map_err(Error::invalid)?);
        }
    }
    let ordering = statements[0]
        .as_ref()
        .map(|statement| row_order(codes[0], statement.columns()))
        .unwrap_or(RowOrder::Exact);
    let details = report.postgres.as_mut().unwrap();
    details.ordering_policy = ordering.description().into();
    details.order_note = matches!(ordering, RowOrder::Exact)
        .then(|| "order not total: peers compared exactly".into());
    let mut active: Vec<_> = statements.iter().map(Option::is_some).collect();
    let calls = TimingCalls {
        pg,
        tables,
        ordering: &ordering,
        seed: parsed.generation_seed,
    };
    let check_suite = |client: &mut Client,
                       report: &mut Report<'_>,
                       active: &mut [bool],
                       replay: Option<&Prepared>,
                       mut wall: Option<&mut [Duration]>|
     -> SqlResult<bool> {
        let phase = if replay.is_some() {
            "preflight"
        } else {
            "postcheck"
        };
        for (case_index, args) in cases.iter().enumerate() {
            if Instant::now() >= deadline {
                return Err("SQL wall budget exhausted in correctness checks".into());
            }
            let event = (phase, &[case_index as u64][..]);
            let base_start = Instant::now();
            let (base_output, _) = calls.call(
                client,
                statements[0].as_ref().unwrap(),
                args,
                deadline,
                event,
            )?;
            let base = base_output.fingerprint(&ordering);
            let m = measurements(report, 0);
            let check_digest = crate::diagnostics::digest(&format!(
                "{}:{base:?}",
                m.check_digest.as_deref().unwrap_or("")
            ));
            m.check_digest = Some(check_digest.clone());
            *m.edge_cases_passed.get_or_insert(0) += 1;
            if let Some(wall) = wall.as_deref_mut() {
                wall[0] += base_start.elapsed();
            }
            if let Some(replay) = replay {
                let (repeated, _) = calls.call(client, replay, args, deadline, event)?;
                if repeated.fingerprint(&ordering) != base {
                    report.record_original_not_repeatable(&format!(
                        "SQL correctness case {case_index}"
                    ));
                    return Ok(false);
                }
            }
            for i in 1..codes.len() {
                if !active[i] {
                    continue;
                }
                let variant_start = Instant::now();
                let result = calls.call(
                    client,
                    statements[i].as_ref().unwrap(),
                    args,
                    deadline,
                    event,
                );
                match result {
                    Ok((v, _)) if v.fingerprint(&ordering) == base => {
                        let m = measurements(report, i);
                        m.check_digest = Some(check_digest.clone());
                        *m.edge_cases_passed.get_or_insert(0) += 1;
                    }
                    Ok((v, _)) => {
                        active[i] = false;
                        fail_variant(
                            report,
                            i,
                            format!(
                                "row/column/type/NULL/order/affected-state mismatch: {}",
                                output_difference(&base_output, &v, &ordering)
                            ),
                        );
                    }
                    Err(e) => {
                        active[i] = false;
                        fail_variant(report, i, e);
                    }
                }
                if let Some(wall) = wall.as_deref_mut() {
                    wall[i] += variant_start.elapsed();
                }
            }
        }
        Ok(true)
    };
    let mut check_walls = vec![Duration::ZERO; statements.len()];
    let initial_checks = (|| -> SqlResult<bool> {
        let replay = prepare_timing_statement(
            client,
            codes[0],
            &types,
            false,
            deadline,
            ("replay", None, 0),
        )?;
        check_suite(
            client,
            report,
            &mut active,
            Some(&replay),
            Some(&mut check_walls),
        )
    })();
    match initial_checks {
        Ok(true) => (),
        Ok(false) => return Ok(()),
        Err(e) => {
            fail_variant(report, 0, e);
            report.quick_budget_reached = matches!(mode, Mode::Quick) && Instant::now() >= deadline;
            report.decision = selection::Decision::original(if report.quick_budget_reached {
                "quick budget reached: correctness checks incomplete; original retained"
            } else {
                "baseline_execution_failed"
            });
            return Ok(());
        }
    }
    let explain_reserve = Duration::from_millis(pg.statement_timeout_ms * 2 + 100);
    let sampling_cutoff = |active: &[bool]| {
        sql_sampling_deadline(
            deadline,
            start,
            surviving_check_wall(&check_walls, active),
            explain_reserve,
        )
    };
    for (i, c) in report.candidates.iter_mut().enumerate() {
        if active[i + 1] {
            c.status = "passed";
        }
    }
    let workload_batch = parsed
        .active_workload
        .then(|| crate::workload::Batch::new(&parsed.manifest.inputs.cases));
    let initial_count = workload_batch.map_or(1, |batch| batch.iterations(1));
    let mut iterations = vec![initial_count; pg.scales.len()];
    let mut samples = vec![vec![Vec::new(); pg.scales.len()]; codes.len()];
    let mut batch_ordinal = 1u64;
    let mut deferred_mismatch = None;
    let mut capped = false;
    let all_cached = |active: &[bool]| active.iter().enumerate().all(|(i, a)| !*a || cache.hit(i));
    let sizes = pg.scales.iter().map(|s| s.size).collect::<Vec<_>>();
    let eligible: Vec<_> = std::iter::once(true)
        .chain(
            report
                .candidates
                .iter()
                .map(|candidate| candidate.selection_ineligible_reason.is_none()),
        )
        .collect();
    let finalists = |active: &[bool], samples: &[Vec<Vec<f64>>]| {
        let eligible_active: Vec<_> = active
            .iter()
            .zip(&eligible)
            .map(|(&active, &eligible)| active && eligible)
            .collect();
        cache.confirmation_order(
            &eligible_active,
            samples,
            &sizes,
            parsed.manifest.thresholds,
        )
    };
    // Cache hits can skip primary samples, but a nominated pair must use the
    // same freshly calibrated batch contract as primary sampling.
    let needs_calibration = !all_cached(&active) || !finalists(&active, &samples).is_empty();
    // Use a separate prepared object even on the same connection: PostgreSQL
    // can choose custom vs generic plans based on each statement's executions.
    let oracle = if needs_calibration && Instant::now() < sampling_cutoff(&active) {
        match prepare_timing_statement(
            client,
            codes[0],
            &types,
            false,
            deadline,
            ("oracle", None, 0),
        ) {
            Ok(statement) => Some(statement),
            Err(e) => {
                fail_variant(report, 0, e);
                report.decision = selection::Decision::original("baseline_execution_failed");
                return Ok(());
            }
        }
    } else {
        None
    };
    // The pilot takes one full workload cycle (one call for generated sizes).
    // Every surviving primary statement gets the exact same warm-up arguments,
    // including cache hits that will later skip primary sampling.
    let mut calibrated_scales = 0;
    'calibrate: for (scale, count) in iterations.iter_mut().enumerate() {
        if !needs_calibration {
            break;
        }
        let Some(oracle) = &oracle else {
            capped = true;
            break;
        };
        let pilot_start = Instant::now();
        let batch = match calls.checked_batch(
            client,
            oracle,
            scale,
            batch_ordinal,
            initial_count,
            "calibration",
            sampling_cutoff(&active),
            deadline,
        ) {
            Ok(batch) => batch,
            Err(BatchFailure::Budget) => {
                capped = true;
                break;
            }
            Err(BatchFailure::Execution(reason)) => {
                fail_variant(report, 0, reason);
                report.decision = selection::Decision::original("baseline_execution_failed");
                return Ok(());
            }
            Err(BatchFailure::Mismatch(..)) => unreachable!(),
        };
        batch_ordinal += 1;
        let mut baseline_time = 0.;
        let mut baseline_wall = Duration::ZERO;
        for i in 0..codes.len() {
            if !active[i] {
                continue;
            }
            let result = calls.measure_batch(
                client,
                statements[i].as_ref().unwrap(),
                &batch,
                "calibration",
                sampling_cutoff(&active),
                deadline,
                &mut measurements(report, i).timed_calls_checked,
            );
            match result {
                Ok(time) => {
                    if i == 0 {
                        baseline_time = time;
                        baseline_wall = pilot_start.elapsed();
                    }
                }
                Err(BatchFailure::Budget) => {
                    capped = true;
                    break 'calibrate;
                }
                Err(BatchFailure::Mismatch(..)) if i == 0 => {
                    report.record_original_not_repeatable(&format!(
                        "SQL calibration size {}",
                        sizes[scale]
                    ));
                    return Ok(());
                }
                Err(error) => {
                    active[i] = false;
                    fail_variant(
                        report,
                        i,
                        batch_failure_reason(
                            error,
                            &batch,
                            i,
                            "calibration",
                            &mut deferred_mismatch,
                        ),
                    );
                    if i == 0 {
                        report.decision =
                            selection::Decision::original("baseline_execution_failed");
                        return Ok(());
                    }
                }
            }
        }
        let wall_per_call = baseline_wall.as_secs_f64() / (2 * initial_count) as f64;
        let rounds = if matches!(mode, Mode::Quick) { 3. } else { 12. };
        let wall_cap = (sampling_cutoff(&active)
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 0.5
            / (rounds
                * pg.scales.len() as f64
                * (active.iter().filter(|v| **v).count() + 1) as f64
                * wall_per_call.max(0.000001)))
        .floor()
        .max(1.) as usize;
        let target = if matches!(mode, Mode::Quick) {
            2_000.
        } else {
            20_000.
        };
        *count = ((target / baseline_time.max(1.)).ceil().clamp(1., 64.) as usize).min(wall_cap);
        if let Some(batch) = workload_batch {
            *count = batch.iterations(*count);
        }
        calibrated_scales += 1;
    }
    report
        .postgres
        .as_mut()
        .unwrap()
        .calibrated_iterations_per_size = iterations.clone();
    let mut stopped_by_bounds = false;
    let mut previous_round = Duration::from_millis(50);
    let projection_setup = start.elapsed();
    for round in 0..selection::maximum_samples(mode) {
        if capped || all_cached(&active) {
            break;
        }
        let Some(oracle) = &oracle else {
            capped = true;
            break;
        };
        if sampling_cutoff(&active).saturating_duration_since(primary_admission_now())
            < previous_round.mul_f64(1.4)
        {
            capped = true;
            break;
        }
        let phase = "sample";
        let mut round_samples = vec![vec![0.; pg.scales.len()]; codes.len()];
        let mut walls = Vec::with_capacity(pg.scales.len());
        'scales: for (scale, count) in iterations.iter().enumerate() {
            let oracle_start = Instant::now();
            let batch = match calls.checked_batch(
                client,
                oracle,
                scale,
                batch_ordinal,
                *count,
                phase,
                sampling_cutoff(&active),
                deadline,
            ) {
                Ok(batch) => batch,
                Err(BatchFailure::Budget) => {
                    capped = true;
                    break 'scales;
                }
                Err(BatchFailure::Execution(reason)) => {
                    active[0] = false;
                    fail_variant(report, 0, reason);
                    break 'scales;
                }
                Err(BatchFailure::Mismatch(..)) => unreachable!(),
            };
            batch_ordinal += 1;
            let mut wall = PrimaryBatchWall {
                oracle: oracle_start.elapsed(),
                variants: vec![Duration::ZERO; codes.len()],
            };
            for offset in 0..codes.len() {
                let i = (round + offset) % codes.len();
                if !active[i] || cache.hit(i) {
                    continue;
                }
                let variant_start = Instant::now();
                match calls.measure_batch(
                    client,
                    statements[i].as_ref().unwrap(),
                    &batch,
                    phase,
                    sampling_cutoff(&active),
                    deadline,
                    &mut measurements(report, i).timed_calls_checked,
                ) {
                    Ok(time) => {
                        wall.variants[i] = variant_start.elapsed();
                        round_samples[i][scale] = time;
                    }
                    Err(BatchFailure::Budget) => {
                        capped = true;
                        break 'scales;
                    }
                    Err(error) => {
                        active[i] = false;
                        fail_variant(
                            report,
                            i,
                            batch_failure_reason(error, &batch, i, "timed", &mut deferred_mismatch),
                        );
                        if i == 0 {
                            break 'scales;
                        }
                    }
                }
            }
            walls.push(wall);
        }
        if capped || !active[0] {
            break;
        }
        previous_round = projected_primary_round(&walls, &active);
        if round == 0 && matches!(mode, Mode::Precise) {
            describe_primary_projection(
                report,
                projection_setup,
                surviving_check_wall(&check_walls, &active),
                previous_round,
            );
        }
        for i in 0..codes.len() {
            if active[i] && !cache.hit(i) {
                for (samples, time) in samples[i].iter_mut().zip(&round_samples[i]) {
                    samples.push(*time);
                }
            }
        }
        if matches!(mode, Mode::Precise) && round + 1 >= selection::minimum_samples(mode) {
            let stable = samples.iter().enumerate().all(|(i, sizes)| {
                !active[i]
                    || cache.hit(i)
                    || sizes.iter().all(|v| {
                        crate::execution::summarize(1, v).is_some_and(|t| {
                            (t.confidence_us.upper - t.confidence_us.lower) / t.median_us <= 0.05
                        })
                    })
            });
            let decided =
                cache.sampling_decided(&active, &samples, &sizes, parsed.manifest.thresholds);
            if stable || decided {
                stopped_by_bounds = decided && !stable;
                break;
            }
        }
    }
    // Cache hints nominate finalists only. No confirmation inherits another
    // variant's primary history or an earlier finalist's original statement.
    let order = finalists(&active, &samples);
    let deadlines =
        crate::cache::confirmation_deadlines(Instant::now(), sampling_cutoff(&active), order.len());
    for (index, pair_deadline) in order.into_iter().zip(deadlines) {
        let pair_check_wall = check_walls[0].saturating_add(check_walls[index]);
        let measure_deadline =
            sql_sampling_deadline(pair_deadline, start, pair_check_wall, Duration::ZERO);
        if calibrated_scales != sizes.len() || Instant::now() >= measure_deadline {
            capped = true;
            let reason = if calibrated_scales != sizes.len() {
                "budget reached: fresh SQL calibration incomplete"
            } else {
                "budget reached"
            };
            let mut confirmation = crate::report::CacheConfirmation::incomplete(reason.into());
            confirmation.calibrated_iterations_per_size = iterations[..calibrated_scales].to_vec();
            report.candidates[index - 1].record_cache_confirmation(confirmation, true);
            continue;
        }
        let oracle = oracle.as_ref().expect("SQL calibration requires an oracle");
        let result = (|| -> Result<(crate::report::CacheConfirmation, bool), (usize, String)> {
            let packed = statements[index].as_ref().unwrap().packed;
            let candidate_types = variant_types(pg, packed).map_err(|e| (index, e))?;
            let make_statement = |client: &mut Client, i, types: &[Type], packed| {
                prepare_timing_statement(
                    client,
                    codes[i],
                    types,
                    packed,
                    pair_deadline,
                    ("confirmation", Some(index), i),
                )
                .map_err(|e| (i, e))
            };
            let original = make_statement(client, 0, &types, false)?;
            let candidate = make_statement(client, index, &candidate_types, packed)?;
            let pair = [&original, &candidate];
            calls.check_confirmation_pair(
                client,
                pair,
                &cases,
                measure_deadline,
                "prime",
                index,
            )?;
            let largest = sizes.len() - 1;
            let mut fresh = [vec![Vec::new(); sizes.len()], vec![Vec::new(); sizes.len()]];
            let mut previous_pair_round = Duration::ZERO;
            let mut confirmation_budget = false;
            const WARMUP_BATCHES: usize = 2;
            'pairs: for round in 0..(WARMUP_BATCHES + selection::maximum_samples(mode)) {
                if measure_deadline.saturating_duration_since(Instant::now())
                    <= previous_pair_round.mul_f64(1.4)
                {
                    confirmation_budget = true;
                    break;
                }
                let round_start = Instant::now();
                let phase = if round < WARMUP_BATCHES {
                    "warmup"
                } else {
                    "confirm"
                };
                let mut round_times = Vec::with_capacity(sizes.len());
                for (scale, &count) in iterations.iter().enumerate() {
                    // Identical parameter batches at each round/scale for every
                    // finalist, in a separate domain from primary sampling.
                    let ordinal = (1u64 << 63) | (round * sizes.len() + scale) as u64;
                    let batch = match calls.checked_batch(
                        client,
                        oracle,
                        scale,
                        ordinal,
                        count,
                        phase,
                        measure_deadline,
                        pair_deadline,
                    ) {
                        Ok(batch) => batch,
                        Err(BatchFailure::Budget) => {
                            confirmation_budget = true;
                            break 'pairs;
                        }
                        Err(BatchFailure::Execution(reason)) => return Err((0, reason)),
                        Err(BatchFailure::Mismatch(..)) => unreachable!(),
                    };
                    let mut times = [0.; 2];
                    for position in [round % 2, (round + 1) % 2] {
                        let i = if position == 0 { 0 } else { index };
                        times[position] = match calls.measure_batch(
                            client,
                            pair[position],
                            &batch,
                            phase,
                            measure_deadline,
                            pair_deadline,
                            &mut measurements(report, i).timed_calls_checked,
                        ) {
                            Ok(time) => time,
                            Err(BatchFailure::Budget) => {
                                confirmation_budget = true;
                                break 'pairs;
                            }
                            Err(BatchFailure::Execution(reason)) => return Err((i, reason)),
                            Err(BatchFailure::Mismatch(..)) => {
                                return Err((
                                    i,
                                    format!("cache confirmation: {phase} output mismatch"),
                                ));
                            }
                        };
                    }
                    round_times.push(times);
                }
                previous_pair_round = round_start.elapsed();
                if round >= WARMUP_BATCHES {
                    // Do not retain partial rounds: each size needs the same
                    // fresh pair count, including the sizes used by the guard.
                    for (scale, [base, candidate]) in round_times.into_iter().enumerate() {
                        fresh[0][scale].push(base);
                        fresh[1][scale].push(candidate);
                    }
                }
                if fresh[0][largest].len() >= selection::minimum_samples(mode)
                    && sql_timing(sizes[largest], &fresh[0][largest])
                        .zip(sql_timing(sizes[largest], &fresh[1][largest]))
                        .is_some_and(|(b, c)| {
                            selection::bounds_decided(&b, &c, parsed.manifest.thresholds, mode)
                        })
                {
                    break;
                }
            }
            calls.check_confirmation_pair(
                client,
                pair,
                &cases,
                pair_deadline,
                "pair_postcheck",
                index,
            )?;
            let mut confirmation = crate::report::CacheConfirmation::measured(
                &sizes,
                &fresh[0],
                &fresh[1],
                parsed.manifest.thresholds,
                mode,
            );
            confirmation.calibrated_iterations_per_size = iterations.clone();
            confirmation.set_common_batches(&fresh[1], &iterations, mode);
            if confirmation_budget && confirmation.samples < selection::minimum_samples(mode) {
                confirmation.reason = Some("budget reached".into());
            }
            Ok((confirmation, confirmation_budget))
        })();
        match result {
            Ok((confirmation, confirmation_budget)) => {
                capped |= confirmation_budget;
                let budget_incomplete =
                    confirmation_budget && confirmation.samples < selection::minimum_samples(mode);
                report.candidates[index - 1]
                    .record_cache_confirmation(confirmation, budget_incomplete);
            }
            Err((i, reason)) => {
                // A postcheck deliberately runs beyond the sampling cutoff.
                // Its mismatch or execution failure must never be reclassified
                // from the clock: only explicit BatchFailure::Budget above
                // denotes an incomplete sampling lap.
                record_confirmation_failure(report, &mut active, index, i, reason, &iterations);
                if i == 0 {
                    break;
                }
            }
        }
    }
    if active[0]
        && let Err(e) = check_suite(client, report, &mut active, None, None)
    {
        active[0] = false;
        fail_variant(report, 0, e);
    }
    for i in 0..codes.len() {
        let m = measurements(report, i);
        m.samples_per_size = samples[i].iter().map(Vec::len).collect();
        m.post_timing_checks_passed = active[i];
        m.sampling_status = Some(
            if capped {
                "evaluation budget reached; complete earlier rounds retained"
            } else if matches!(mode, Mode::Quick) {
                "quick exploratory range"
            } else {
                "adaptive 8–128 rounds; descriptive range (decision, precision, or cap)"
            }
            .into(),
        );
        for (scale, data) in samples[i].iter().enumerate() {
            if let Some(t) = sql_timing(pg.scales[scale].size, data) {
                m.timings_per_size.push(t);
            }
        }
        m.confidence_level = selection::confidence_level(&m.timings_per_size);
        if !capped && matches!(mode, Mode::Precise) {
            m.sampling_status = Some(
                if m.timings_per_size
                    .last()
                    .is_some_and(selection::interval_resolved)
                {
                    "stable: median interval half-width <=5%"
                } else {
                    if stopped_by_bounds {
                        "bound decision resolved; median interval wider than 5%"
                    } else {
                        "round cap reached: median interval wider than 5%"
                    }
                }
                .into(),
            );
        }
    }
    for (i, enabled) in active.iter().enumerate() {
        if *enabled {
            cache.apply(i, measurements(report, i));
        }
    }
    report.quick_budget_reached =
        matches!(mode, Mode::Quick) && (capped || Instant::now() >= deadline);
    let evaluations: Vec<_> = report
        .candidates
        .iter()
        .enumerate()
        .map(|(i, c)| Evaluation {
            id: c.id.into(),
            passed: active[i + 1]
                && c.selection_ineligible_reason.is_none()
                && c.measurements.timings_per_size.len() == pg.scales.len(),
            timings: c.measurements.timings_per_size.clone(),
        })
        .collect();
    report.decision = if !active[0] {
        selection::Decision::original("baseline_execution_failed")
    } else if report.original_measurements.timings_per_size.len() != pg.scales.len() {
        selection::Decision::original("baseline_timing_incomplete")
    } else {
        cache.select(
            &report.original_measurements.timings_per_size,
            &evaluations,
            &report
                .candidates
                .iter()
                .map(|c| &c.measurements)
                .collect::<Vec<_>>(),
            parsed.manifest.thresholds,
        )
    };
    if report.candidates.is_empty() && active[0] {
        report.decision = selection::Decision::original("no_candidates");
    }
    if active[0]
        && deadline.saturating_duration_since(Instant::now())
            > Duration::from_millis(pg.statement_timeout_ms * 2 + 100)
    {
        let args = encode_args(&pg.parameters, &pg.scales[pg.scales.len() - 1].args)
            .map_err(Error::invalid)?;
        let winner = report
            .candidates
            .iter()
            .position(|c| c.id == report.decision.winner)
            .map_or(0, |i| i + 1);
        let details = report.postgres.as_mut().unwrap();
        details.explain_original = explain(client, codes[0], &args, pg, false)
            .unwrap_or_else(|e| vec![format!("EXPLAIN failed: {e}")]);
        details.explain_winner = explain(
            client,
            codes[winner],
            &args,
            pg,
            winner > 0 && parsed.manifest.candidates[winner - 1].sql_pack,
        )
        .unwrap_or_else(|e| vec![format!("EXPLAIN failed: {e}")]);
    }
    // Named input sets share a wall deadline, including with the generated
    // set. Do not spend any of that budget on optional diagnostic queries.
    if !parsed.active_workload
        && parsed.manifest.workload.is_empty()
        && let Some(mismatch) = deferred_mismatch
        && let Some(diagnostic_deadline) = mismatch_diagnostic_deadline(Instant::now(), deadline)
    {
        let detail = calls
            .mismatch_detail(client, (codes[0], &types), &mismatch, diagnostic_deadline)
            .unwrap_or_else(|e| format!("$: diagnostic unavailable: {e}"));
        let reason = format!(
            "{} output mismatch; diagnostic rerun: {detail}",
            mismatch.phase
        );
        let index = mismatch.index;
        if let Some(failure) = measurements(report, index).edge_cases_failed.last_mut() {
            *failure = reason.clone();
        }
        if index > 0 {
            report.candidates[index - 1].reason = Some(reason);
        }
    }
    for (offset, (c, e)) in report.candidates.iter_mut().zip(&evaluations).enumerate() {
        c.not_selected_reason = c.reason.clone().or_else(|| {
            if let Some(reason) = c.selection_ineligible_reason {
                return Some(reason.into());
            }
            if capped
                && (e.timings.len() != pg.scales.len()
                    || report.original_measurements.timings_per_size.len() != pg.scales.len())
            {
                return Some("budget reached".into());
            }
            cache
                .cached_not_selected_reason(
                    offset + 1,
                    &c.measurements,
                    &report.original_measurements.timings_per_size,
                    e,
                    parsed.manifest.thresholds,
                    &report.decision,
                )
                .or_else(|| {
                    selection::not_selected_reason(
                        &report.original_measurements.timings_per_size,
                        e,
                        parsed.manifest.thresholds,
                        &report.decision,
                        mode,
                    )
                })
        });
        if c.id == report.decision.winner {
            c.status = "winner";
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn confirmation_failure_invalidates_variant_even_after_sampling_cutoff() {
        let parsed = crate::manifest::parse(
            br#"{
                "version":1,"language":"sql",
                "original":{"code":"SELECT $1::int AS n"},
                "candidates":[{"id":"copy","code":"SELECT ($1::int) AS n","source":"agent"}],
                "inputs":{"cases":[{"args":[1]}]},
                "postgres":{"template":"fixture","parameters":[{"type":"int"}],
                    "scales":[{"size":1,"args":[1],"jitter":[1]},
                        {"size":2,"args":[2],"jitter":[1]},{"size":3,"args":[3],"jitter":[1]}]}
            }"#,
        )
        .unwrap();
        // Simulate the error path after the soft cutoff, while a postcheck's
        // separate deadline is still open. Neither failure can be budgeted away.
        let now = Instant::now();
        let cutoff = now - Duration::from_millis(1);
        let postcheck_deadline = now + Duration::from_secs(1);
        assert!(cutoff < now && now < postcheck_deadline);
        for (failed, reason) in [(0, "baseline execution failure"), (1, "postcheck mismatch")] {
            let mut report = Report::step1(&parsed, Mode::Precise);
            let mut active = [true, true];
            record_confirmation_failure(
                &mut report,
                &mut active,
                1,
                failed,
                reason.into(),
                &[4, 5, 6],
            );
            assert!(!active[failed]);
            assert_eq!(
                measurements(&mut report, failed).edge_cases_failed,
                [reason]
            );
            let confirmation = report.candidates[0]
                .measurements
                .cache_confirmation
                .as_ref()
                .unwrap();
            assert_eq!(confirmation.reason.as_deref(), Some(reason));
            assert_eq!(confirmation.calibrated_iterations_per_size, [4, 5, 6]);
            assert!(!confirmation.confirmed);
        }
    }

    #[test]
    fn runtime_estimate_counts_only_sql_oracle_and_sampled_survivors() {
        let ms = super::Duration::from_millis;
        // Slot 3 succeeded at the first size, then failed at the second size.
        // Slot 2 is cached; slot 1 is the only fresh, surviving candidate.
        let mut walls = [
            PrimaryBatchWall {
                oracle: ms(17),
                variants: vec![ms(101), ms(203), ms(0), ms(4000)],
            },
            PrimaryBatchWall {
                oracle: ms(31),
                variants: vec![ms(53), ms(79), ms(0), ms(0)],
            },
        ];
        let active = [true, true, true, false];
        assert_eq!(
            projected_primary_round(&walls, &active),
            ms(17 + 101 + 203 + 31 + 53 + 79)
        );
        // Cache filtering comes from the actual dispatch, not a second plan.
        walls[0].variants[0] = Duration::ZERO;
        walls[1].variants[0] = Duration::ZERO;
        assert_eq!(
            projected_primary_round(&walls, &active),
            ms(17 + 203 + 31 + 79)
        );
        assert_eq!(
            surviving_check_wall(&[ms(2), ms(5), ms(3), ms(4000)], &active),
            ms(10)
        );
    }

    #[test]
    fn runtime_estimate_for_sql_is_informational_even_when_the_plan_exceeds_the_wall_cap() {
        let parsed = crate::manifest::parse(
            br#"{
                "version":1,"language":"sql",
                "original":{"code":"SELECT $1::int AS n"},
                "candidates":[{"id":"copy","code":"SELECT ($1::int) AS n","source":"agent"}],
                "inputs":{"cases":[{"args":[1]}]},
                "postgres":{"template":"fixture","parameters":[{"type":"int"}],
                    "scales":[{"size":1,"args":[1],"jitter":[1]},
                        {"size":2,"args":[2],"jitter":[1]},{"size":3,"args":[3],"jitter":[1]}]}
            }"#,
        )
        .unwrap();
        let mut report = Report::step1(&parsed, Mode::Precise);
        let initial_decision = report.decision.reason.clone();
        let secs = Duration::from_secs;
        // One complete lap fits the 60 s budget (12 s already spent, 38 s
        // sampling, 9 s postcheck reserve). Eight such laps don't fit.
        describe_primary_projection(&mut report, secs(12), secs(6), secs(38));
        let estimate = report.pre_run_estimate.as_ref().unwrap();
        assert_eq!(estimate.setup_ms, 18_000.);
        assert_eq!(estimate.round_ms, 38_000.);
        assert_eq!(estimate.min_rounds, 8);
        assert!(!estimate.limit_enforced);
        assert_eq!(estimate.min_estimated_ms, 322_000.);
        assert!(estimate.min_estimated_ms > 60_000.);
        assert!(estimate.min_estimated_ms < estimate.limit_ms as f64);
        assert!(estimate.estimated_ms > estimate.limit_ms as f64);
        assert_eq!(report.decision.reason, initial_decision);

        // Even if the wall cap is increased later, description never refuses.
        describe_primary_projection(&mut report, secs(12), secs(6), secs(100));
        let estimate = report.pre_run_estimate.as_ref().unwrap();
        assert!(estimate.min_estimated_ms > estimate.limit_ms as f64);
        assert_eq!(report.decision.reason, initial_decision);
    }

    #[test]
    fn postgres_workload_cutoff_before_first_primary_lap_has_no_estimate() {
        let _database_lock = database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP PostgreSQL workload cutoff: disposable server URL unset");
            return;
        };
        let base = crate::manifest::parse(
            br#"{
                "version":1,"language":"sql",
                "original":{"code":"SELECT $1::int AS n"},
                "candidates":[{"id":"copy","code":"SELECT ($1 + 0)::int AS n","source":"agent"}],
                "inputs":{"cases":[{"args":[3]}]},
                "postgres":{"template":"fixture","parameters":[{"type":"int"}],
                    "scales":[{"size":1,"args":[1],"jitter":[1]},
                        {"size":2,"args":[2],"jitter":[1]},{"size":3,"args":[3],"jitter":[1]}]},
                "workload":[{"name":"mixed","cases":[{"args":[1]},{"args":[2]}]}]
            }"#,
        )
        .unwrap();
        let parsed = crate::workload::activate(&base, &base.manifest.workload[0]).unwrap();
        let mode = Mode::Precise;
        let pg = parsed.manifest.postgres.as_ref().unwrap();
        assert_eq!(pg.scales.len(), 1);
        assert_eq!(pg.scales[0].size, 2);
        assert_eq!(
            pg.active_workload.as_ref().unwrap(),
            &vec![vec![Value::from(1)], vec![Value::from(2)]]
        );
        let mut report = Report::step1(&parsed, mode);
        report.postgres = Some(SqlDetails::new(pg, mode, parsed.generation_seed, false));
        let cache = crate::cache::Session::new(None, &parsed, "test", None, mode);
        let mut client = Client::connect(&url, NoTls).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let clock_reads = std::cell::Cell::new(0);
        let (result, trace) = crate::timing_trace::collect(true, || {
            evaluate_queries(
                &mut client,
                &parsed,
                mode,
                pg,
                &[
                    &parsed.manifest.original.code,
                    &parsed.manifest.candidates[0].code,
                ],
                &BTreeSet::new(),
                &mut report,
                start,
                deadline,
                &cache,
                // Advance only the primary lap admission clock. Real SQL
                // calibration and reserved post-checks still run.
                || {
                    clock_reads.set(clock_reads.get() + 1);
                    deadline
                },
            )
        });
        result.unwrap();
        assert_eq!(clock_reads.get(), 1);
        let trace = serde_json::to_value(trace.unwrap()).unwrap();
        assert_eq!(trace["truncated"], false);
        let actors = trace["actors"].as_array().unwrap();
        assert!(
            actors
                .iter()
                .all(|actor| actor["operations"].get("sample").is_none()),
            "primary sampling dispatched after the admission cutoff: {trace:#}"
        );
        for (role, variant) in [("oracle", 0), ("primary", 0), ("primary", 1)] {
            let actor = actors
                .iter()
                .find(|a| a["role"] == role && a["variant"] == variant)
                .expect("missing SQL timing actor");
            assert_eq!(actor["operations"]["calibration"], 2, "{actor:#}");
        }
        assert!(report.pre_run_estimate.is_none());
        assert_eq!(report.decision.winner, "original");
        assert_eq!(report.decision.reason, "baseline_timing_incomplete");
        assert!(!report.quick_budget_reached);
        for m in [
            &report.original_measurements,
            &report.candidates[0].measurements,
        ] {
            assert!(
                m.sampling_status
                    .as_deref()
                    .unwrap()
                    .starts_with("evaluation budget reached")
            );
            assert_eq!(m.samples_per_size, [0]);
            assert_eq!(m.timed_calls_checked, 2);
            assert!(m.post_timing_checks_passed);
        }
    }

    #[test]
    fn mismatch_diagnostic_keeps_a_fixed_budget_and_a_shared_deadline_reserve() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(mismatch_diagnostic_deadline(now, now + ms(199)), None);
        assert_eq!(
            mismatch_diagnostic_deadline(now, now + ms(200)),
            Some(now + ms(100))
        );
        assert_eq!(
            mismatch_diagnostic_deadline(now, now + ms(60_000)),
            Some(now + ms(100))
        );
    }

    #[test]
    fn adoption_state_rechecks_restrictions_while_locked() {
        let _database_lock = super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP locked adoption contract: disposable server URL unset");
            return;
        };
        let name = format!("adopt_recheck_{}", std::process::id());
        let locked = format!("{name}_lock");
        let mut a = Client::connect(&url, NoTls).unwrap();
        a.batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .unwrap();
        struct Cleanup {
            url: String,
            name: String,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(mut a) = Client::connect(&self.url, NoTls) {
                    let _ = a.batch_execute(&format!("DROP DATABASE {}", self.name));
                }
            }
        }
        let _cleanup = Cleanup {
            url,
            name: name.clone(),
        };
        assert!(adoption_state(&mut a, &name).is_ok());
        for (setting, reason) in [
            ("IS_TEMPLATE true", "datistemplate=true"),
            ("ALLOW_CONNECTIONS false", "datallowconn=false"),
            ("COMMENT", "existing comment"),
        ] {
            let mut tx = a.transaction().unwrap();
            tx.batch_execute(&format!(
                "ALTER DATABASE {name} RENAME TO {locked}; ALTER DATABASE {locked} RENAME TO {name}"
            ))
            .unwrap();
            let sql = if setting == "COMMENT" {
                format!("COMMENT ON DATABASE {name} IS 'existing fixture description'")
            } else {
                format!("ALTER DATABASE {name} {setting}")
            };
            tx.batch_execute(&sql).unwrap();
            let e = adoption_state(&mut tx, &name).unwrap_err();
            assert!(e.to_string().contains(reason), "{e}");
            tx.rollback().unwrap();
        }
        assert!(adoption_state(&mut a, &name).is_ok());
    }

    #[test]
    fn final_sql_interval_matches_the_sampling_interval() {
        let mut data: Vec<f64> = (0..28).map(|i| 1000.0 + f64::from(i)).collect();
        data[27] = 2000.0;
        let stopping = crate::execution::summarize(10, &data).unwrap();
        let final_timing = super::sql_timing(10, &data).unwrap();
        assert_eq!(
            final_timing.confidence_us.upper,
            stopping.confidence_us.upper
        );
        assert_eq!(
            final_timing.confidence_us.lower,
            stopping.confidence_us.lower
        );
        assert!(super::selection::interval_resolved(&final_timing));
    }

    #[test]
    fn sql_outlier_pair_does_not_veto_a_resolved_fivefold_gain() {
        let mut base = vec![100.0; 28];
        base[0] = 80.0;
        base[27] = 120.0;
        let baseline = super::sql_timing(10, &base).unwrap();
        let fast = super::sql_timing(10, &[20.0; 28]).unwrap();
        let decision = super::selection::select(
            &[baseline],
            &[super::Evaluation {
                id: "rewrite".into(),
                passed: true,
                timings: vec![fast],
            }],
            crate::manifest::Thresholds::default(),
            crate::Mode::Precise,
        );
        assert_eq!(decision.winner, "rewrite");
    }
    use super::*;
    #[test]
    fn scratch_names_are_unique_under_concurrent_equal_clock_ticks() {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let threads = (0..16)
            .map(|_| {
                let counter = counter.clone();
                std::thread::spawn(move || {
                    (0..32)
                        .map(|_| next_scratch_nonce(&counter, 1_000_000).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let names = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names.len(), 512);
        assert_eq!(names.first(), Some(&1_000_000));
        assert_eq!(names.last(), Some(&1_000_511));
        assert_eq!(
            next_scratch_nonce(&counter, 1).unwrap(),
            1_000_512,
            "clock rollback cannot reuse a name"
        );
        assert!(next_scratch_nonce(&std::sync::atomic::AtomicU64::new(u64::MAX), 1).is_err());
    }

    use serde_json::json;

    #[test]
    fn json_features_do_not_change_sql_parameters_or_row_fingerprints() {
        let values = crate::json_input::parse(
            br#"{"language":"sql","values":[1.00,1.0,1,-0,-0.0,9007199254740993]}"#,
        )
        .unwrap();
        let values = values["values"].as_array().unwrap();
        let encoded = values
            .iter()
            .map(|value| ParameterType::Numeric {}.encode(value).unwrap().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            encoded,
            ["1.0", "1.0", "1", "-0.0", "-0.0", "9007199254740993"]
        );
        let output = |zero: f64, integer: bool| Output {
            columns: vec![
                ("zero".into(), 701, -1),
                ("nan".into(), 701, -1),
                ("one".into(), if integer { 20 } else { 701 }, -1),
            ],
            rows: vec![vec![
                Some(zero.to_be_bytes().to_vec()),
                Some(f64::NAN.to_be_bytes().to_vec()),
                Some(if integer {
                    1_i64.to_be_bytes().to_vec()
                } else {
                    1_f64.to_be_bytes().to_vec()
                }),
            ]],
            affected: 1,
            state: vec![],
        };
        let reference = output(-0.0, false).fingerprint(&RowOrder::Exact);
        assert_eq!(reference, output(-0.0, false).fingerprint(&RowOrder::Exact));
        assert_ne!(reference, output(0.0, false).fingerprint(&RowOrder::Exact));
        assert_ne!(reference, output(-0.0, true).fingerprint(&RowOrder::Exact));
        assert_eq!(sql_cell(701, &Some(f64::NAN.to_be_bytes().to_vec())), "NaN");
        assert_eq!(sql_cell(701, &Some(1_f64.to_be_bytes().to_vec())), "1");
    }
    #[test]
    fn readable_sql_first_difference_keeps_wire_equality() {
        let output = |value: Option<Vec<u8>>| Output {
            columns: vec![("total".into(), 23, -1)],
            rows: vec![vec![value]],
            affected: 1,
            state: vec![],
        };
        assert_eq!(
            output_difference(
                &output(None),
                &output(Some(0i32.to_be_bytes().to_vec())),
                &RowOrder::Exact
            ),
            "$.rows[0].total: expected NULL, actual 0"
        );
        assert_eq!(sql_cell(25, &Some(b"lbs".to_vec())), "\"lbs\"");
        assert_eq!(sql_cell(701, &Some((-0f64).to_be_bytes().to_vec())), "-0");
        assert_eq!(
            sql_cell(1700, &Some(vec![0, 2, 0, 0, 0, 0, 0, 2, 0, 1, 19, 136])),
            "1.50"
        );
    }
    #[test]
    fn dangerous_sql_fails_closed_before_connection() {
        for code in [
            "DROP TABLE orders",
            "CREATE TABLE t (n int)",
            "ALTER SYSTEM SET work_mem='1MB'",
            "COPY t TO PROGRAM 'true'",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT pg_catalog.pg_read_file('/etc/passwd')",
            "SELECT dblink('db','SELECT 1')",
            "SELECT set_config('statement_timeout','0',false)",
            "SELECT nextval('x')",
            "SELECT pg_notify('x','y')",
            "SELECT $1[pg_read_file('/etc/passwd')]",
            "SELECT pg_terminate_backend(1)",
            "SELECT 1; SELECT 2",
            "SELECT 1 INTO temp_table",
            "SELECT * FROM otherdb.public.orders",
            "SELECT * FROM pg_catalog.pg_database",
            "SELECT * FROM generate_series(1,10)",
            "SELECT 'x'::regclass",
            "SELECT 1 OPERATOR(public.===) 1",
            "SELECT * FROM t FOR UPDATE",
            "UPDATE t SET n=DEFAULT",
        ] {
            assert!(check_sql(code, true).is_err(), "{code}");
        }
    }
    #[test]
    fn default_mode_refuses_writes_and_writing_mode_is_narrow() {
        assert!(check_sql("UPDATE t SET n=1 RETURNING n", false).is_err());
        assert!(check_sql("UPDATE t SET n=1 RETURNING n", true).is_ok());
        assert!(check_sql("DELETE FROM t WHERE n=1 RETURNING n", true).is_ok());
        assert!(check_sql("DROP TABLE t", true).is_err());
    }
    #[test]
    fn order_rule_ignores_subqueries_comments_and_literals() {
        assert!(
            check_sql("SELECT id FROM t ORDER BY id", false)
                .unwrap()
                .ordered
        );
        assert!(
            check_sql("(SELECT id FROM t ORDER BY id)", false)
                .unwrap()
                .ordered
        );
        assert!(
            !check_sql("SELECT id FROM (SELECT id FROM t ORDER BY id) s", false)
                .unwrap()
                .ordered
        );
        assert!(
            !check_sql("SELECT 'ORDER BY; DROP TABLE x' /* ORDER BY id */", false)
                .unwrap()
                .ordered
        );
        assert!(check_sql("SELECT 1; -- one trailing terminator", false).is_ok());
    }
    #[test]
    fn parser_collects_nested_tables_and_only_public_relations() {
        let c=check_sql("SELECT c.id,(SELECT sum(o.amount) FROM orders o WHERE o.customer_id=c.id) FROM public.customers c",false).unwrap();
        assert_eq!(
            c.tables,
            BTreeSet::from(["orders".into(), "customers".into()])
        );
        for table in ["\"Customers\"", "private.orders", "db.public.orders"] {
            assert!(check_sql(&format!("SELECT * FROM {table}"), false).is_err());
        }
    }
    #[test]
    fn ctes_resolve_nested_and_forward_relation_scopes() {
        for code in [
            "WITH x AS (SELECT id FROM orders), y AS (SELECT id FROM x) SELECT * FROM y",
            "WITH x AS (WITH y AS (SELECT id FROM orders) SELECT * FROM y) SELECT * FROM x",
            "WITH x AS (SELECT id FROM x) SELECT * FROM x",
            "WITH x AS (SELECT id FROM y), y AS (SELECT id FROM orders) SELECT * FROM x",
            "WITH x AS (SELECT id FROM public.x) SELECT * FROM x",
        ] {
            let c = check_sql(code, false).unwrap_or_else(|e| panic!("{code}: {e}"));
            let expected = if code.contains("FROM public.x")
                || code == "WITH x AS (SELECT id FROM x) SELECT * FROM x"
            {
                vec!["x"]
            } else if code.contains("FROM y),") {
                vec!["orders", "y"]
            } else {
                vec!["orders"]
            };
            assert_eq!(
                c.tables,
                expected.into_iter().map(String::from).collect(),
                "{code}"
            );
        }
        assert!(
            check_sql("WITH RECURSIVE x AS (SELECT 1) SELECT * FROM x", false)
                .unwrap_err()
                .contains("RECURSIVE")
        );
        let write = "WITH x AS (DELETE FROM orders WHERE id=$1 RETURNING id) SELECT * FROM x";
        assert!(check_sql(write, false).is_err());
        assert_eq!(
            check_sql(write, true).unwrap().tables,
            BTreeSet::from(["orders".into()])
        );
    }
    #[test]
    fn inserts_values_select_and_returning_require_writing() {
        for code in [
            "INSERT INTO orders (id, customer_id, amount) VALUES ($1, 2, 3) RETURNING id",
            "INSERT INTO orders (id, customer_id, amount) SELECT $1, 2, 3",
            "WITH x AS (SELECT id FROM customers) INSERT INTO orders (id) SELECT id FROM x RETURNING id",
            "WITH x AS (INSERT INTO orders (id) VALUES ($1) RETURNING id) SELECT * FROM x",
        ] {
            assert!(check_sql(code, false).is_err());
            assert!(check_sql(code, true).is_ok(), "{code}");
        }
    }
    #[test]
    fn trim_forms_are_admitted_and_nested_expressions_remain_checked() {
        for sql in [
            "SELECT btrim(' x '), ltrim(' x '), rtrim(' x ')",
            "SELECT btrim('xxax', 'x'), ltrim('xxa', 'x'), rtrim('axx', 'x')",
            "SELECT trim(' x '), trim(FROM ' x '), trim(LEADING FROM ' x ')",
            "SELECT trim(TRAILING FROM ' x '), trim(BOTH 'x' FROM 'xxaxx')",
            "SELECT trim(/* comment */ FROM ' x ')",
            "SELECT trim(LEADING ' x '), trim(TRAILING ' x '), trim(BOTH ' x ')",
        ] {
            assert!(check_sql(sql, false).is_ok(), "{sql}");
        }
        for sql in [
            "SELECT btrim()",
            "SELECT ltrim('a','b','c')",
            "SELECT trim(FROM random()::text)",
            "SELECT trim('xxax', 'x')",
            "SELECT trim(FROM 'xxax', 'x')",
        ] {
            assert!(check_sql(sql, false).is_err(), "{sql}");
        }
    }
    #[test]
    fn sql_allowlist_refusals_name_the_specific_item() {
        for (code, detail) in [
            (
                "SELECT repeat('private value'::text, 2::int)",
                "function repeat",
            ),
            (
                "SELECT trim(BOTH random()::text FROM 'abc')",
                "function random",
            ),
            (
                "SELECT demo.demo_function(1::demo_type('FAKE_PRIVATE_SQL_VALUE'))",
                "function demo.demo_function",
            ),
            (
                "SELECT 1::demo_type('FAKE_PRIVATE_SQL_VALUE')",
                "type demo_type",
            ),
            (
                r#"SELECT 1::demo."named(type)"('FAKE_PRIVATE_SQL_VALUE')[]"#,
                r#"type demo."named(type)""#,
            ),
            ("SELECT 1::varchar(123)", "type VARCHAR"),
            (
                "SELECT VARCHAR(123) 'FAKE_PRIVATE_SQL_VALUE'",
                "type VARCHAR",
            ),
            ("SELECT 2 ^ 3", "operator ^"),
            ("SELECT 'x'::uuid", "type UUID"),
        ] {
            assert_eq!(
                check_sql(code, false).unwrap_err(),
                format!("{detail} is outside the safe allowlist")
            );
        }
    }
    #[test]
    fn deterministic_temporal_and_json_shapes_are_admitted() {
        for code in [
            "SELECT date_trunc('day', TIMESTAMP '2024-03-10 01:59:59'), EXTRACT(year FROM DATE '2024-01-01')",
            "SELECT age(DATE '2024-03-01', DATE '2024-02-01'), make_interval(days => 2)",
            "SELECT to_char(DATE '2024-01-01', 'YYYY-MM-DD'), to_date('2024-01-01', 'YYYY-MM-DD')",
            "SELECT TIMESTAMP '2024-01-01 00:00:00' AT TIME ZONE 'UTC'",
            "SELECT jsonb_build_object('a',1)->>'a', jsonb_agg(id), json_agg(id) FROM orders",
            "SELECT '{\"a\":1}'::jsonb @> '{\"a\":1}'::jsonb",
            "SELECT * FROM jsonb_path_query('[1,2]'::jsonb, '$[*]')",
        ] {
            assert!(check_sql(code, false).is_ok(), "{code}");
        }
        for code in [
            "SELECT now()",
            "SELECT age(DATE '2024-01-01')",
            "SELECT to_char($1, $2)",
        ] {
            assert!(check_sql(code, false).is_err(), "{code}");
        }
    }
    #[test]
    fn fixed_special_temporal_values_remain_allowed() {
        for code in [
            "SELECT 'epoch'::timestamptz",
            "SELECT 'infinity'::date, '-infinity'::timestamp",
            "SELECT 'allballs'::time",
            "SELECT TIME 'allballs', TIMESTAMP 'epoch'",
            "SELECT (' EPOCH ')::timestamptz, $$allballs$$::time",
        ] {
            assert!(check_sql(code, false).is_ok(), "{code}");
        }
    }
    #[test]
    fn raw_relative_literals_cannot_be_implicitly_date_coerced() {
        for code in [
            "SELECT * FROM date_rows WHERE stamp='today'",
            "SELECT CASE WHEN true THEN stamp ELSE 'tomorrow' END FROM date_rows",
            "SELECT coalesce(stamp,'yesterday') FROM date_rows",
            "SELECT ' NoW '",
            "SELECT E' TODAY '",
            "SELECT $$ yesterday $$",
            r"SELECT U&'\0074oday'",
            r"SELECT E'\x74oday'",
        ] {
            assert!(check_sql(code, false).is_err(), "{code}");
        }
        for code in [
            "SELECT 'today'::text, TEXT 'tomorrow'",
            "SELECT ('now')::text='now'::text",
            "SELECT E'now'::text, $$yesterday$$::text",
            r"SELECT U&'\0074oday'::text",
            "SELECT to_date('today','YYYY'), to_timestamp('now','YYYY')",
            "SELECT 'allballs'",
        ] {
            assert!(check_sql(code, false).is_ok(), "{code}");
        }
    }
    #[test]
    fn temporal_casts_require_fixed_literals_or_known_temporal_values() {
        assert!(
            check_sql_with_parameters("SELECT $1::date", false, &[ParameterType::Timestamptz {}])
                .is_ok()
        );
        assert!(
            check_sql_with_parameters("SELECT $1::date", false, &[ParameterType::Text {}]).is_err()
        );
        for code in [
            "SELECT ('now')::timestamptz",
            "SELECT 'now'::text::timestamptz",
            "SELECT ('to'||'day')::date",
            "SELECT (SELECT v::date FROM (VALUES ('today'::text)) AS t(v))",
            "SELECT (SELECT 'today'::text)::date",
            "SELECT value::date FROM fixture_rows",
            "SELECT $1::date",
            "SELECT age('today','yesterday')",
            "SELECT EXTRACT(YEAR FROM 'now')",
            "SELECT 'now' AT TIME ZONE 'UTC'",
            "SELECT '12:00'::timestamp",
        ] {
            assert!(check_sql(code, false).is_err(), "{code}");
        }
        for code in [
            "SELECT ('2024-01-01')::date",
            "SELECT (DATE '2024-01-01')::timestamp",
            "SELECT '2024-01-01'::date::timestamp",
            "SELECT to_date('2024-01-01','YYYY-MM-DD')::timestamp",
            "SELECT to_timestamp('2024-01-01','YYYY-MM-DD')::date",
            "SELECT TIME '12:00:00', '12:00:00'::time",
            "SELECT 'infinity'::date, '-infinity'::timestamp",
        ] {
            assert!(check_sql(code, false).is_ok(), "{code}");
        }
    }
    #[test]
    fn configurable_parameter_cap_has_default_and_hard_bounds() {
        let inputs = Inputs {
            must_differ: None,
            cases: vec![],
            generated_sizes: None,
            types: None,
            seed: None,
        };
        for (n, cap, accepted) in [
            (16, None, true),
            (17, None, false),
            (17, Some(32), true),
            (64, Some(64), true),
            (65, Some(64), false),
            (1, Some(65), false),
            (0, Some(0), false),
        ] {
            let mut v = serde_json::to_value(options()).unwrap();
            v["parameters"] = json!(vec![json!({"type":"int"}); n]);
            for scale in v["scales"].as_array_mut().unwrap() {
                scale["args"] = json!(vec![1; n]);
                scale["jitter"] = json!(vec![1; n]);
            }
            if let Some(cap) = cap {
                v["max_parameters"] = json!(cap);
            }
            let valid = serde_json::from_value::<PostgresOptions>(v)
                .is_ok_and(|p| p.validate(&inputs).is_ok());
            assert_eq!(valid, accepted, "n={n} cap={cap:?}");
        }
    }
    #[test]
    fn multiset_hash_retains_duplicates_and_nulls() {
        let mut a = vec![vec![None], vec![Some(vec![1])], vec![Some(vec![1])]];
        let mut b = a.clone();
        b.reverse();
        assert_ne!(
            hash_rows(&mut a.clone(), true),
            hash_rows(&mut b.clone(), true)
        );
        assert_eq!(hash_rows(&mut a, false), hash_rows(&mut b, false));
        b.pop();
        assert_ne!(hash_rows(&mut a, false), hash_rows(&mut b, false));
        assert_ne!(
            hash_rows(&mut [vec![None]], true),
            hash_rows(&mut [vec![Some(vec![])]], true)
        );
    }
    #[test]
    fn wire_parameters_preserve_bigints_numerics_array_escaping_and_nulls() {
        assert_eq!(
            ParameterType::Bigint {}
                .encode(&json!("9223372036854775807"))
                .unwrap(),
            Some("9223372036854775807".into())
        );
        assert_eq!(
            ParameterType::Numeric {}
                .encode(&json!("12345678901234567890.001"))
                .unwrap(),
            Some("12345678901234567890.001".into())
        );
        let t: ParameterType = serde_json::from_value(
            json!({"type":"array","items":{"type":"nullable","items":{"type":"text"}}}),
        )
        .unwrap();
        assert_eq!(t.pg_type(0).unwrap(), Type::TEXT_ARRAY);
        assert_eq!(
            t.encode(&json!([null, "NULL", "a\"b", "x\\y"])).unwrap(),
            Some("{NULL,\"NULL\",\"a\\\"b\",\"x\\\\y\"}".into())
        );
        assert!(ParameterType::Int {}.encode(&json!(2147483648i64)).is_err());
        assert!(ParameterType::Int {}.encode(&Value::Null).is_err());
    }
    #[test]
    fn dst_and_nullable_generated_edges_are_present() {
        let t: ParameterType =
            serde_json::from_value(json!({"type":"nullable","items":{"type":"timestamptz"}}))
                .unwrap();
        let cases: Vec<_> = (0..24).map(|i| t.edge(i)).collect();
        assert!(cases.contains(&Value::Null));
        assert!(cases.contains(&json!("2024-11-03T01:30:00-04:00")));
        assert!(cases.contains(&json!("2024-11-03T01:30:00-05:00")));
    }
    fn options() -> PostgresOptions {
        serde_json::from_value(json!({"template":"snail_tpl_unit","parameters":[{"type":"int"},{"type":"int"}],"scales":[{"size":1,"args":[1,1],"jitter":[1000,1000]},{"size":10,"args":[10,10],"jitter":[1000,1000]},{"size":100,"args":[100,100],"jitter":[1000,1000]}]})).unwrap()
    }
    #[test]
    fn seeded_batches_are_fresh_reproducible_and_argument_specific() {
        let p = options();
        let a = batch_args(&p, 0, 1, 0, 42).unwrap();
        let b = batch_args(&p, 0, 2, 0, 42).unwrap();
        assert_ne!(a[0].0, a[1].0);
        assert_ne!(a[0].0, b[0].0);
        assert_eq!(a[0].0, batch_args(&p, 0, 1, 0, 42).unwrap()[0].0);
    }
    #[test]
    fn text_and_timestamp_batches_can_vary_without_an_integer_parameter() {
        assert_eq!(
            ParameterType::Text {}.jitter(&json!("x"), 42).unwrap(),
            json!("x_42")
        );
        assert_eq!(
            ParameterType::Timestamptz {}
                .jitter(&json!("2024-03-10T01:59:59-05:00"), 1)
                .unwrap(),
            json!("2024-03-10T02:00:00-05:00")
        );
        assert!(ParameterType::Int {}.jitter(&json!(i32::MAX), 1).is_err());
    }
    #[test]
    fn sql_schema_is_strict_and_bounds_scales_and_freshness() {
        let inputs = Inputs {
            must_differ: None,
            cases: vec![],
            generated_sizes: None,
            types: None,
            seed: None,
        };
        let mut p = options();
        assert!(p.validate(&inputs).is_ok());
        p.scales[0].jitter = vec![0, 0];
        assert!(p.validate(&inputs).is_err());
        p = options();
        p.scales[0].args = vec![];
        assert!(p.validate(&inputs).is_err());
        p = options();
        p.statement_timeout_ms = 0;
        assert!(p.validate(&inputs).is_err());
        assert!(serde_json::from_value::<ParameterType>(json!({"type":"int","typo":1})).is_err());
        for name in [
            "postgres",
            "snail_tpl_bad-name",
            "snail_tpl_x;drop database postgres",
            &"snail_tpl_".repeat(10),
        ] {
            assert!(template_name(name).is_err());
        }
    }
    #[test]
    fn scratch_drop_has_checkpoint_budget_and_keeps_short_lock_timeout() {
        let _database_lock = super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP scratch cleanup contract: disposable server URL unset");
            return;
        };
        let name = format!("snail_tpl_cleanup_{}", std::process::id());
        let c = config(&url).unwrap();
        struct TemplateCleanup(Config, String);
        impl Drop for TemplateCleanup {
            fn drop(&mut self) {
                if let Ok(mut client) = admin(&self.0, &self.1) {
                    let _ = client.batch_execute("SET statement_timeout='30s'");
                    let _ = client
                        .batch_execute(&format!("DROP DATABASE IF EXISTS {}", quote(&self.1)));
                }
            }
        }
        let _template = TemplateCleanup(c.clone(), name.clone());
        refresh_template(&url, &name, "CREATE TABLE cleanup_probe(n int)").unwrap();
        let mut scratch = Scratch::create(c.clone(), &name, None).unwrap();
        let before: String = scratch
            .admin
            .query_one("SHOW statement_timeout", &[])
            .unwrap()
            .get(0);
        assert_eq!(before, "2s");
        scratch.cleanup().unwrap();
        let timeout: String = scratch
            .admin
            .query_one("SHOW statement_timeout", &[])
            .unwrap()
            .get(0);
        let lock: String = scratch
            .admin
            .query_one("SHOW lock_timeout", &[])
            .unwrap()
            .get(0);
        assert_eq!(
            timeout, "30s",
            "DROP includes PostgreSQL's forced checkpoint, not just lock acquisition"
        );
        assert_eq!(lock, "500ms");
        scratch.cleanup().unwrap(); // same Drop fallback remains idempotent
        drop(scratch);
    }
    #[test]
    fn real_transactions_rollback_and_server_readonly() {
        let _database_lock = super::database_test_lock();
        let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
            eprintln!("SKIP real transaction proof: SNAIL_TEST_PG_URL unset");
            return;
        };
        let name = format!("snail_tpl_tx_{}", std::process::id());
        let c = config(&url).unwrap();
        struct TemplateCleanup(Config, String);
        impl Drop for TemplateCleanup {
            fn drop(&mut self) {
                let _ = admin(&self.0, &self.1).and_then(|mut c| {
                    c.batch_execute(&format!("DROP DATABASE IF EXISTS {}", quote(&self.1)))
                        .map_err(|e| runtime(pg_error(e)))
                });
            }
        }
        let _template = TemplateCleanup(c.clone(), name.clone());
        // This CREATE/INSERT transaction really commits before the clone is made.
        refresh_template(
            &url,
            &name,
            "CREATE TABLE tx_data (n int); INSERT INTO tx_data VALUES (7);",
        )
        .unwrap();
        let mut scratch = Scratch::create(c, &name, None).unwrap();
        let mut client = scratch.config.connect(NoTls).unwrap();
        let mut pg = options();
        pg.writing = true;
        let tables = BTreeSet::from(["tx_data".into()]);
        let stmt = Prepared {
            trace: None,
            inner: client
                .prepare("UPDATE tx_data SET n=n+1 RETURNING n")
                .unwrap(),
            packed: false,
        };
        for _ in 0..2 {
            let (out, _) = run_call(
                &mut client,
                &stmt,
                &[],
                &pg,
                &tables,
                Instant::now() + Duration::from_secs(2),
                ("transaction_test", &[]),
            )
            .unwrap();
            assert_eq!(out.affected, 1);
            // Independent autocommit SELECT, not another rollback wrapper.
            assert_eq!(
                client
                    .query_one("SELECT n FROM tx_data", &[])
                    .unwrap()
                    .get::<_, i32>(0),
                7
            );
        }
        pg.writing = false;
        let reason = run_call(
            &mut client,
            &stmt,
            &[],
            &pg,
            &tables,
            Instant::now() + Duration::from_secs(2),
            ("transaction_test", &[]),
        )
        .err()
        .unwrap();
        assert!(reason.contains("25006"), "{reason}");
        assert_eq!(
            client
                .query_one("SELECT n FROM tx_data", &[])
                .unwrap()
                .get::<_, i32>(0),
            7
        );
        drop(client);
        scratch.cleanup().unwrap();
    }
    #[test]
    fn imports_cannot_manage_databases_roles_or_external_io() {
        validate_import(include_str!("../tests/fixtures/postgres.sql")).unwrap();
        for code in [
            "ALTER DATABASE postgres SET statement_timeout='1ms'",
            "DROP DATABASE postgres",
            "CREATE DATABASE x",
            "CREATE ROLE x",
            "CREATE EXTENSION dblink",
            "SELECT dblink('db','SELECT 1')",
            "SELECT pg_read_file('/etc/passwd')",
            "COPY x TO PROGRAM 'true'",
            "CREATE TABLE x AS SELECT pg_read_file('/etc/passwd')",
            "CREATE TABLE pg_catalog.x (n int)",
            "COMMIT",
        ] {
            assert!(validate_import(code).is_err(), "{code}");
        }
    }
    #[test]
    fn array_boundary_cases_are_untimed_large_and_have_nonzero_null_suffixes() {
        let t:ParameterType=serde_json::from_value(serde_json::json!({"type":"nullable","items":{"type":"array","items":{"type":"nullable","items":{"type":"int"}}}})).unwrap();
        let cases = t.array_boundaries();
        for n in [5, 9, 17, 64, 4093, 4096] {
            let arrays: Vec<_> = cases
                .iter()
                .filter_map(Value::as_array)
                .filter(|a| a.len() == n)
                .collect();
            assert_eq!(arrays.len(), 2);
            assert!(
                arrays
                    .iter()
                    .any(|a| a[4..].iter().any(|v| v.as_i64().is_some_and(|n| n != 0)))
            );
            assert!(arrays.iter().any(|a| a[4..].contains(&Value::Null)));
        }
        for c in &cases {
            t.encode(c).unwrap();
        }
    }
    #[test]
    fn plaintext_hosts_are_explicit_local_or_require_opt_in() {
        for u in [
            "postgres://localhost/postgres",
            "postgres://127.0.0.1/postgres",
            "postgres://[::1]/postgres",
            "host=/tmp dbname=postgres",
            "host=localhost hostaddr=127.0.0.1 dbname=postgres",
        ] {
            config(u).unwrap();
        }
        for u in [
            "postgres://192.0.2.1/postgres",
            "host=localhost hostaddr=192.0.2.1 dbname=postgres",
            "host=localhost,remote.invalid dbname=postgres",
            "postgres:///postgres",
            "postgres://127.0.0.2/postgres",
        ] {
            assert!(config(u).is_err(), "{u}");
            config_with_options(
                u,
                RunOptions {
                    allow_remote_plaintext: true,
                    ..RunOptions::default()
                },
            )
            .unwrap();
        }
    }
    #[test]
    fn peer_sort_preserves_group_order_duplicates_nulls_and_wire_values() {
        let cell = |s: &str| Some(s.as_bytes().to_vec());
        let cols = vec![("id".into(), 25, -1), ("key".into(), 25, -1)];
        let a = vec![
            vec![cell("2"), cell("a")],
            vec![cell("1"), cell("a")],
            vec![cell("3"), None],
        ];
        let mut b = a.clone();
        b.swap(0, 1);
        let mut sorted = a.clone();
        sort_peers(&mut sorted, &cols, &[1]);
        sort_peers(&mut b, &cols, &[1]);
        assert_eq!(sorted, b);
        let mut wrong = a.clone();
        wrong.reverse();
        sort_peers(&mut wrong, &cols, &[1]);
        assert_ne!(wrong, sorted);
        assert_eq!(
            peer_cell(701, &Some(0f64.to_be_bytes().to_vec())),
            peer_cell(701, &Some((-0f64).to_be_bytes().to_vec()))
        );
        let n = |scale: u8| Some(vec![0, 1, 0, 0, 0, 0, 0, scale, 0, 1]);
        assert_eq!(peer_cell(1700, &n(1)), peer_cell(1700, &n(2)));
        let array = |f: f64| {
            let mut b = vec![];
            for n in [1i32, 0, 701, 1, 1, 8] {
                b.extend(n.to_be_bytes());
            }
            b.extend(f.to_be_bytes());
            Some(b)
        };
        assert_eq!(peer_cell(1022, &array(0.)), peer_cell(1022, &array(-0.)));
        assert_ne!(array(0.), array(-0.));
        assert_ne!(n(1), n(2)); // Equality of returned cells remains exact, unlike peer keys.
    }
    #[test]
    fn stale_names_require_exact_namespace_valid_timestamp_and_full_hour() {
        let now = 10_000_000_000_000;
        for prefix in ["snail_run_", "codeopt_run_"] {
            assert!(stale_scratch_name(&format!("{prefix}123_1"), now));
            for suffix in [
                "123_99999999999999",
                "x_1",
                "1_2_extra",
                "4294967296_1",
                "123_6400000000000",
                "123_6400000000001",
                "123_0_extra",
                "_1",
                "1_",
            ] {
                let name = format!("{prefix}{suffix}");
                assert!(!stale_scratch_name(&name, now), "{name}");
            }
        }
        for name in ["snail_tpl_123_1", "other_snail_run_123_1"] {
            assert!(!stale_scratch_name(name, now), "{name}");
        }
    }
}
