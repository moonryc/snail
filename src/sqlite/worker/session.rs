//! Persistent owned-worker session for the shared execution scheduler.
//!
//! Every variant worker derives the comparison policy from the ORIGINAL
//! statement against its own integrity-checked catalog; the parent never
//! supplies schema facts or an ordering decision. One read-only prepared VM
//! lives for the whole session. Any native failure ends the session: equal
//! resource failures are never reported as comparable outcomes.
use super::*;
use crate::python::input_policy::Generation;
use crate::python::inputs::Budget;
use crate::sqlite::connection::{Connection, Prepared};
use crate::sqlite::input_policy::SqlitePolicy;
use crate::sqlite::parameters::{Parameter, ParameterType};
use crate::sqlite::result::ResultSet;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Instant;

const MAX_CASES: usize = 4096;
const MAX_BATCH: usize = 65_536;
const EDGE_CASES: u32 = 33;
const SEEDED_CASES: u32 = 16;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionPlan {
    pub original_sql: String,
    pub sql: String,
    pub parameters: Vec<ParameterType>,
    pub cases: Vec<Vec<Value>>,
    pub generation_seed: u32,
    pub workload: bool,
    pub size: u32,
}

impl SessionPlan {
    pub(super) fn validate(&self) -> Result<(), Error> {
        let sql = |text: &str| {
            text.trim().is_empty() || text.len() > crate::sqlite::resources::MAX_SQL_BYTES as usize
        };
        if sql(&self.original_sql)
            || sql(&self.sql)
            || self.parameters.len() > 64
            || self.cases.len() > MAX_CASES
            || !(1..=1_000_000).contains(&self.size)
            || (self.workload && self.cases.is_empty())
        {
            return Err(Error::invalid("invalid SQLite session bounds"));
        }
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Typed argument identity: storage tag, exact integer/float bits and lengths.
fn arguments_hash(arguments: &[Parameter]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"snail-sqlite-arguments-v1");
    hash.update((arguments.len() as u64).to_le_bytes());
    for value in arguments {
        match value {
            Parameter::Null => hash.update([0]),
            Parameter::Integer(value) => {
                hash.update([1]);
                hash.update(value.to_le_bytes());
            }
            Parameter::Real(value) => {
                hash.update([2]);
                hash.update(value.to_bits().to_le_bytes());
            }
            Parameter::Text(value) => {
                hash.update([3]);
                hash.update((value.len() as u64).to_le_bytes());
                hash.update(value.as_bytes());
            }
            Parameter::Blob(value) => {
                hash.update([4]);
                hash.update((value.len() as u64).to_le_bytes());
                hash.update(value);
            }
        }
    }
    hex(&hash.finalize())
}

fn charge(arguments: &[Parameter], budget: &mut Budget) -> Result<(), Error> {
    budget.charge(32)?;
    for value in arguments {
        budget.charge(32)?;
        match value {
            Parameter::Text(text) => budget.add_bytes(text.len())?,
            Parameter::Blob(bytes) => budget.add_bytes(bytes.len())?,
            _ => (),
        }
    }
    Ok(())
}

struct Outcome {
    hash: Value,
    /// Built only for a diagnostic request, never for checked or timed batches.
    leaves: Option<Vec<Value>>,
}

fn leaves(result: &ResultSet, hash: &Value) -> Vec<Value> {
    // Diagnostic leaves are bounded strings: identities and shapes, never rows.
    let columns = serde_json::to_string(
        &result
            .columns
            .iter()
            .take(64)
            .map(|name| name.chars().take(64).collect::<String>())
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default();
    vec![
        json!({"path":"$.arguments","value":hash["arguments"]}),
        json!({"path":"$.columns","value":columns}),
        json!({"path":"$.rows.length","value":result.rows.len().to_string()}),
        json!({"path":"$.outcome","value":hash["outcome"]}),
    ]
}

struct Driver<'p, 'c, 'r> {
    prepared: &'p mut Prepared<'c, 'r>,
    role: &'p WorkerRole,
    policy: Option<SqlitePolicy>,
    input_types: Value,
    cases: Vec<Vec<Parameter>>,
    size: u32,
    workload: bool,
    batch: Option<Vec<Vec<Parameter>>>,
    completed: Option<Vec<Value>>,
    leaves: Vec<Value>,
}

impl Driver<'_, '_, '_> {
    /// One complete read transaction: typed binds, full materialization,
    /// reset/clear, rollback and image revalidation. Returns body nanoseconds.
    fn run(&mut self, inputs: &[Vec<Parameter>]) -> Result<(Vec<Outcome>, u64), Error> {
        self.run_with(inputs, false)
    }
    fn run_with(
        &mut self,
        inputs: &[Vec<Parameter>],
        diagnose: bool,
    ) -> Result<(Vec<Outcome>, u64), Error> {
        self.role.recheck()?;
        let ordered = self.prepared.ordered();
        let mut batch = self.prepared.batch().map_err(unavailable)?;
        let mut outcomes = Vec::with_capacity(inputs.len());
        let mut body_ns = 0u64;
        for arguments in inputs {
            let invocation = batch.run(arguments).map_err(unavailable)?;
            let ns = u64::try_from(invocation.elapsed.as_nanos())
                .ok()
                .filter(|ns| *ns > 0)
                .ok_or_else(|| unavailable("invalid SQLite invocation clock"))?;
            body_ns = body_ns
                .checked_add(ns)
                .ok_or_else(|| unavailable("SQLite invocation interval overflow"))?;
            let fingerprint = invocation
                .result
                .fingerprint(ordered)
                .map_err(unavailable)?;
            let hash =
                json!({"outcome":hex(&fingerprint.digest),"arguments":arguments_hash(arguments)});
            let leaves = diagnose.then(|| leaves(&invocation.result, &hash));
            outcomes.push(Outcome { hash, leaves });
        }
        batch.finish().map_err(unavailable)?;
        self.role.recheck()?;
        Ok((outcomes, body_ns))
    }

    fn one(&mut self, arguments: Vec<Parameter>) -> Result<Outcome, Error> {
        let (mut outcomes, _) = self.run_with(&[arguments], true)?;
        outcomes
            .pop()
            .ok_or_else(|| unavailable("missing SQLite outcome"))
    }

    fn batch_args(
        &self,
        batch: u32,
        call: u32,
        budget: &mut Budget,
    ) -> Result<Vec<Parameter>, Error> {
        match &self.policy {
            Some(policy) if !self.workload => policy.batch(0, self.size, batch, call, budget),
            _ => {
                if self.cases.is_empty() {
                    return Err(unsupported("missing explicit SQLite inputs"));
                }
                let arguments = &self.cases[batch.wrapping_add(call) as usize % self.cases.len()];
                charge(arguments, budget)?;
                Ok(arguments.clone())
            }
        }
    }

    fn generated(&self, name: &str, budget: &mut Budget) -> Result<Vec<Parameter>, Error> {
        let parts: Vec<&str> = name.split(':').collect();
        let number = |part: usize| {
            parts
                .get(part)
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| unsupported("invalid SQLite diagnostic case"))
        };
        let policy = self.policy.as_ref();
        match parts.as_slice() {
            ["explicit", _] => {
                let arguments = self
                    .cases
                    .get(number(1)? as usize)
                    .ok_or_else(|| unsupported("unknown SQLite diagnostic case"))?;
                charge(arguments, budget)?;
                Ok(arguments.clone())
            }
            ["edge", _] if !self.workload && number(1)? < EDGE_CASES => policy
                .ok_or_else(|| unsupported("no generated SQLite inputs"))?
                .generated(
                    Generation {
                        index: number(1)?,
                        size: 12,
                        edge: true,
                        ordinal: number(1)?,
                        ..Generation::default()
                    },
                    budget,
                ),
            ["seeded", _] if !self.workload && number(1)? < SEEDED_CASES => policy
                .ok_or_else(|| unsupported("no generated SQLite inputs"))?
                .seeded(number(1)?, budget),
            ["coverage", _] if !self.workload => {
                let policy = policy.ok_or_else(|| unsupported("no generated SQLite inputs"))?;
                let index = number(1)?;
                if index as usize >= policy.coverage_len() {
                    return Err(unsupported("unknown SQLite diagnostic coverage"));
                }
                policy.generated(
                    Generation {
                        index,
                        size: 4,
                        coverage: Some(index as usize),
                        ordinal: index,
                        ..Generation::default()
                    },
                    budget,
                )
            }
            ["boundary", _] if !self.workload => policy
                .ok_or_else(|| unsupported("no generated SQLite inputs"))?
                .boundary_witnesses(budget)?
                .into_iter()
                .nth(number(1)? as usize)
                .ok_or_else(|| unsupported("unknown SQLite boundary case")),
            ["size", _] if number(1)? == self.size => self.batch_args(0, 0, budget),
            _ => Err(unsupported("unknown SQLite diagnostic case")),
        }
    }

    fn check(&mut self) -> Result<Value, Error> {
        let mut budget = Budget::default();
        let mut named = Vec::new();
        for (index, arguments) in self.cases.iter().enumerate() {
            charge(arguments, &mut budget)?;
            named.push((format!("explicit:{index}"), arguments.clone()));
        }
        if let (Some(policy), false) = (&self.policy, self.workload) {
            for index in 0..EDGE_CASES {
                named.push((
                    format!("edge:{index}"),
                    policy.generated(
                        Generation {
                            index,
                            size: 12,
                            edge: true,
                            ordinal: index,
                            record: true,
                            ..Generation::default()
                        },
                        &mut budget,
                    )?,
                ));
            }
            for index in 0..SEEDED_CASES {
                named.push((
                    format!("seeded:{index}"),
                    policy.seeded(index, &mut budget)?,
                ));
            }
            for index in 0..policy.coverage_len() as u32 {
                named.push((
                    format!("coverage:{index}"),
                    policy.generated(
                        Generation {
                            index,
                            size: 4,
                            coverage: Some(index as usize),
                            ordinal: index,
                            record: true,
                            ..Generation::default()
                        },
                        &mut budget,
                    )?,
                ));
            }
            for (index, arguments) in policy
                .boundary_witnesses(&mut budget)?
                .into_iter()
                .enumerate()
            {
                named.push((format!("boundary:{index}"), arguments));
            }
        }
        named.push((
            format!("size:{}", self.size),
            self.batch_args(0, 0, &mut budget)?,
        ));
        let (names, inputs): (Vec<_>, Vec<_>) = named.into_iter().unzip();
        let mut checks = Vec::with_capacity(inputs.len());
        for (chunk_names, chunk) in names.chunks(256).zip(inputs.chunks(256)) {
            let (outcomes, _) = self.run(chunk)?;
            for (name, outcome) in chunk_names.iter().zip(outcomes) {
                checks.push(json!({"name":name,"kind":"return","hash":outcome.hash,"preview":"return","detail":null}));
            }
        }
        Ok(json!({
            "checks":checks,
            "input_types":self.input_types,
            "scaling":self.policy.as_ref().map_or_else(
                || json!({"status":"unscaled","path":null,"template":"fixed","memo_sensitive":true}),
                SqlitePolicy::scaling,
            ),
        }))
    }

    fn fresh_batch(&self, request: &Value) -> Result<Vec<Vec<Parameter>>, Error> {
        let number = |field: &str, maximum: u64| -> Result<u64, Error> {
            request[field]
                .as_u64()
                .filter(|value| *value <= maximum)
                .ok_or_else(|| unsupported("invalid SQLite worker request field"))
        };
        if number("index", 0)? != 0 {
            return Err(unsupported(
                "SQLite has one fixed-template measurement point",
            ));
        }
        let batch = number("batch", u32::MAX.into())? as u32;
        let count = number("count", MAX_BATCH as u64)? as usize;
        if count == 0 {
            return Err(unsupported("empty SQLite batch"));
        }
        let mut budget = Budget::default();
        (0..count)
            .map(|call| self.batch_args(batch, call as u32, &mut budget))
            .collect()
    }

    fn dispatch(&mut self, request: &Value) -> Result<Value, Error> {
        let op = request["op"]
            .as_str()
            .ok_or_else(|| unsupported("missing SQLite worker operation"))?;
        if self.completed.is_some() && op != "batch_result" {
            return Err(unsupported("pending SQLite batch result"));
        }
        match op {
            "check" => {
                self.batch = None;
                self.check()
            }
            "prepare" => {
                // Never retain or reuse a previous prepared batch unnoticed.
                self.batch = Some(self.fresh_batch(request)?);
                Ok(json!({"prepared":true}))
            }
            "oracle" => {
                let inputs = self.fresh_batch(request)?;
                let (outcomes, _) = self.run(&inputs)?;
                Ok(json!({"hashes":outcomes.into_iter().map(|o|o.hash).collect::<Vec<_>>()}))
            }
            "native_sample" => {
                let started = Instant::now();
                let inputs = self
                    .batch
                    .take()
                    .ok_or_else(|| unsupported("SQLite sample not prepared"))?;
                if request["count"].as_u64() != Some(inputs.len() as u64)
                    || request["index"].as_u64() != Some(0)
                {
                    return Err(unsupported(
                        "SQLite sample does not match its prepared batch",
                    ));
                }
                let (outcomes, body_ns) = self.run(&inputs)?;
                let count = outcomes.len();
                self.completed = Some(outcomes.into_iter().map(|o| o.hash).collect());
                let total_ns = u64::try_from(started.elapsed().as_nanos())
                    .map_err(|_| unavailable("invalid SQLite worker clock"))?;
                if body_ns > total_ns {
                    return Err(unavailable("invalid SQLite aggregate invocation clock"));
                }
                // No trusted phase is subtracted from the parent clock.
                Ok(
                    json!({"us":body_ns as f64/1000.0/count as f64,"total_ns":total_ns,"phases_ns":[0,0,0]}),
                )
            }
            "batch_result" => {
                let hashes = self
                    .completed
                    .take()
                    .ok_or_else(|| unsupported("missing completed SQLite batch"))?;
                if request["count"].as_u64() != Some(hashes.len() as u64) {
                    return Err(unsupported("SQLite batch result count mismatch"));
                }
                Ok(json!({"hashes":hashes}))
            }
            "diagnose" => {
                let name = request["name"]
                    .as_str()
                    .filter(|name| name.len() <= 100)
                    .ok_or_else(|| unsupported("invalid SQLite diagnostic name"))?;
                let arguments = self.generated(name, &mut Budget::default())?;
                self.leaves = self.one(arguments)?.leaves.unwrap_or_default();
                Ok(json!({"length":self.leaves.len()}))
            }
            "inspect" => {
                let prefix = request["prefix"]
                    .as_u64()
                    .filter(|value| *value <= 65_536)
                    .ok_or_else(|| unsupported("invalid SQLite inspect prefix"))?
                    as usize;
                let leaf = request["leaf"]
                    .as_u64()
                    .filter(|value| *value <= 65_536)
                    .ok_or_else(|| unsupported("invalid SQLite inspect leaf"))?
                    as usize;
                let bytes = serde_json::to_vec(&self.leaves[..prefix.min(self.leaves.len())])
                    .map_err(|_| unavailable("cannot encode SQLite diagnostics"))?;
                Ok(json!({"hash":hex(&Sha256::digest(bytes)),"leaf":self.leaves.get(leaf)}))
            }
            _ => Err(unsupported(
                "unknown or unsupported SQLite worker operation",
            )),
        }
    }
}

/// Set once the ready line is written; later failures must not emit a second
/// unsolicited startup record into the authenticated protocol stream.
pub(super) static READY_SENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) fn emit(value: &Value) -> Result<(), Error> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|_| unavailable("cannot encode SQLite worker reply"))?;
    if bytes.len() >= FRAME_BYTES {
        return Err(unavailable("SQLite worker reply exceeds frame limit"));
    }
    bytes.push(b'\n');
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    output
        .write_all(&bytes)
        .and_then(|_| output.flush())
        .map_err(|_| unavailable("cannot write SQLite worker reply"))
}

fn read_request(input: &mut impl BufRead) -> Result<Option<Value>, Error> {
    let mut bytes = Vec::new();
    let read = input
        .take((FRAME_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| unavailable("cannot read SQLite worker request"))?;
    if read == 0 {
        return Ok(None);
    }
    if bytes.len() > FRAME_BYTES || bytes.last() != Some(&b'\n') {
        return Err(Error::invalid("invalid SQLite worker request frame"));
    }
    let request: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::invalid("invalid SQLite worker request"))?;
    if request["nonce"].as_str().is_none_or(|nonce| {
        nonce.len() != 32
            || !nonce
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err(Error::invalid("invalid SQLite worker nonce"));
    }
    Ok(Some(request))
}

/// Startup facts reported once. Everything except `statement` must be
/// identical across every variant worker of one run.
fn ready_reply(
    connection: &Connection<'_>,
    stamp: &crate::sqlite::snapshot::ImageStamp,
    layout: (u64, u64, u64),
    ordered: bool,
) -> Result<Value, Error> {
    let setup = connection
        .setup_identity()
        .ok_or_else(|| unavailable("SQLite setup identity unavailable"))?;
    Ok(json!({
        "ready":true,
        "sqlite":{
            "library_version":setup.runtime.version,
            "compile_options":setup.runtime.compile_options,
            "snapshot_sha256":hex(&stamp.digest),
            "file_bytes":stamp.bytes,
            "page_size":layout.0,
            "page_count":layout.1,
            "logical_bytes":layout.2,
            "cache_kib":setup.cache_kib,
            "mmap_bytes":setup.mmap_bytes,
            "hard_heap_bytes":setup.hard_heap_bytes,
            "temp_store_memory":setup.temp_store_memory,
            "defensive":setup.defensive,
            "trusted_schema":setup.trusted_schema,
            "extensions_enabled":setup.extensions_enabled,
            "limits":{
                "length":setup.limits.length,
                "sql_length":setup.limits.sql_length,
                "expression_depth":setup.limits.expression_depth,
                "compound_select":setup.limits.compound_select,
                "variables":setup.limits.variables,
            },
            "statement_timeout_ms":crate::sqlite::resources::STATEMENT_TIMEOUT_MS,
            "comparison":if ordered {"ordered rows (total ORDER BY proven)"} else {"row multiset"},
        },
    }))
}

pub(super) fn serve<'a>(
    ready: &'a crate::sqlite::boundary::Ready<'a>,
    role: &WorkerRole,
    plan: &SessionPlan,
    input: &mut impl BufRead,
) -> Result<(), Error> {
    plan.validate()?;
    let options = crate::sqlite::options::Options {
        template: ready.snapshot().path().to_path_buf(),
        parameters: plan.parameters.clone(),
    };
    let mut cases = options.decode_cases(&plan.cases).map_err(unsupported)?;
    if plan.parameters.is_empty() && cases.is_empty() {
        cases.push(Vec::new());
    }
    let policy = if plan.parameters.is_empty() {
        None
    } else {
        Some(SqlitePolicy::new(
            plan.parameters.clone(),
            plan.generation_seed,
        )?)
    };
    // The pinned library was verified by the parent before launch. Failing to
    // open, configure or integrity-check this copy means an invalid template.
    let invalid = |reason: &'static str| {
        Error::invalid(format!("SQLite template is not a valid database: {reason}"))
    };
    let connection = Connection::open(ready).map_err(invalid)?;
    let result = (|| {
        role.recheck()?;
        let catalog = connection.catalog().map_err(invalid)?;
        let layout = catalog.page_layout().map_err(invalid)?;
        let schema = crate::sqlite::admission::verified_schema(catalog).map_err(unsupported)?;
        let stamp = ready.snapshot().revalidated_stamp().map_err(unsupported)?;
        if !schema.matches_image(&stamp) {
            return Err(unsupported("SQLite schema image changed"));
        }
        // The comparison policy comes from the original statement in every
        // worker, never from the variant itself or the parent.
        let original = crate::sqlite::admission::analyze(&plan.original_sql, &schema)
            .map_err(|reason| unsupported_owned(format!("original SQL: {reason}")))?;
        let ordered = original.ordered();
        if ordered && !original.total_order() {
            return Err(unsupported("original ORDER BY is not proven total"));
        }
        let facts = crate::sqlite::admission::analyze(&plan.sql, &schema)
            .map_err(|reason| unsupported_owned(format!("SQLite admission: {reason}")))?;
        if !facts.same_limit_as(&original) {
            return Err(unsupported(
                "SQLite admission: LIMIT/OFFSET must match the original's exactly (same presence, values and parameters)",
            ));
        }
        if ordered && !(facts.ordered() && facts.total_order()) {
            return Err(unsupported(
                "the original has a total ORDER BY; the variant must prove the same row order",
            ));
        }
        let mut prepared = connection
            .prepare(&plan.sql, &schema, facts, plan.parameters.len(), ordered)
            .map_err(unsupported)?;
        let served = (|| {
            role.recheck()?;
            emit(&ready_reply(&connection, &stamp, layout, ordered)?)?;
            READY_SENT.store(true, std::sync::atomic::Ordering::SeqCst);
            let input_types = policy
                .as_ref()
                .map_or_else(|| json!([]), SqlitePolicy::types);
            let mut driver = Driver {
                prepared: &mut prepared,
                role,
                policy,
                input_types,
                cases,
                size: plan.size,
                workload: plan.workload,
                batch: None,
                completed: None,
                leaves: Vec::new(),
            };
            while let Some(request) = read_request(input)? {
                let result = driver.dispatch(&request);
                let failed = result.is_err();
                let mut response = match result {
                    Ok(value) => value,
                    Err(error) => json!({"error":error.to_string()}),
                };
                response["nonce"] = request["nonce"].clone();
                response["op"] = request["op"].clone();
                response["violation"] = Value::Null;
                response["unresolved_name"] = json!(false);
                emit(&response)?;
                if failed {
                    // A failed native operation poisons the session.
                    return Err(unavailable("SQLite session ended after a failed operation"));
                }
            }
            Ok(())
        })();
        let finalized = prepared.finish().map_err(unavailable);
        served.and(finalized)
    })();
    let closed = connection.close().map_err(unavailable);
    role.recheck()?;
    result.and(closed)
}

fn unsupported_owned(message: String) -> Error {
    Error::new(ExitCode::Unsupported, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_identity_is_typed_and_exact() {
        let a = arguments_hash(&[Parameter::Integer(1)]);
        assert_eq!(a.len(), 64);
        assert_ne!(a, arguments_hash(&[Parameter::Real(1.0)]));
        assert_ne!(a, arguments_hash(&[Parameter::Text("1".into())]));
        assert_ne!(
            arguments_hash(&[Parameter::Real(0.0)]),
            arguments_hash(&[Parameter::Real(-0.0)])
        );
        assert_ne!(
            arguments_hash(&[Parameter::Text("ab".into()), Parameter::Text(String::new())]),
            arguments_hash(&[Parameter::Text("a".into()), Parameter::Text("b".into())])
        );
        assert_ne!(
            arguments_hash(&[Parameter::Blob(vec![])]),
            arguments_hash(&[Parameter::Null])
        );
    }

    #[test]
    fn session_plan_bounds_are_strict() {
        let plan = SessionPlan {
            original_sql: "SELECT id FROM t".into(),
            sql: "SELECT id FROM t".into(),
            parameters: vec![],
            cases: vec![],
            generation_seed: 1,
            workload: false,
            size: 16,
        };
        assert!(plan.validate().is_ok());
        for broken in [
            SessionPlan {
                sql: " ".into(),
                ..plan.clone()
            },
            SessionPlan {
                size: 0,
                ..plan.clone()
            },
            SessionPlan {
                workload: true,
                ..plan.clone()
            },
        ] {
            assert!(broken.validate().is_err());
        }
        assert!(
            serde_json::from_value::<SessionPlan>(serde_json::json!({
                "original_sql":"SELECT 1","sql":"SELECT 1","parameters":[],"cases":[],
                "generation_seed":1,"workload":false,"size":1,"ordered":true
            }))
            .is_err()
        );
    }
}
