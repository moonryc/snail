//! Rust-owned worker framing and clocks. Python receives submitted declarations
//! and fresh builtin data, never this protocol or a driver frame.
use super::canonical::{CheckPhase, Hashes, Prepared, Retained, result_hash};
use super::input_policy::{Coverage, Generation, Policy};
use super::inputs::{Budget, Literal};
use super::isolation::{Inventory, install};
use super::native::{Invocation, Loaded, Native};
use super::{Declaration, Metadata};
use crate::error::{Error, ExitCode};
use crate::manifest::Inputs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::time::Instant;
const MAX_FRAME: usize = 8 * 1024 * 1024;
fn nanoseconds(start: Instant) -> Result<u64, Error> {
    start
        .elapsed()
        .as_nanos()
        .try_into()
        .map_err(|_| unsupported("trusted phase interval overflow"))
}
fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pub metadata: Metadata,
    pub inventory: Inventory,
    pub adapter: PathBuf,
    pub declaration: Declaration,
    pub preloads: Vec<String>,
    pub dependencies: super::dependencies::Prepared,
    pub inputs: Inputs,
    pub sizes: Vec<u32>,
    pub generation_seed: u32,
    pub hash_seed: u32,
    pub workload: bool,
    pub cpu_seconds: u64,
}
struct Batch {
    inputs: Vec<Option<Prepared>>,
    next: usize,
    phase: CheckPhase,
}
struct Pending {
    prepared: Prepared,
    invocation: Invocation,
}
struct Run {
    hash: Hashes,
    retained: Retained,
    ns: u64,
    guards_ns: u64,
    encoding_ns: u64,
    kind: &'static str,
}
struct Driver {
    native: Native,
    policy: Policy,
    cases: Vec<Vec<Literal>>,
    result_cases: HashSet<usize>,
    sizes: Vec<u32>,
    workload: bool,
    batch: Option<Batch>,
    pending: Option<Pending>,
    completed: Option<Vec<Hashes>>,
    leaves: Vec<Value>,
    unresolved: bool,
}
impl Driver {
    fn open(plan: Plan) -> Result<Self, Error> {
        if plan.declaration.code.len() > 256 * 1024
            || !(1..=3).contains(&plan.sizes.len())
            || plan.sizes.iter().any(|size| *size > 1_000_000)
            || !matches!(plan.cpu_seconds, 1..=60)
        {
            return Err(unsupported("invalid Python worker bounds"));
        }
        let loaded = Loaded::open_with_inventory(&plan.metadata, &plan.adapter, &plan.inventory)?;
        install(&plan.inventory.profile(&plan.adapter), plan.cpu_seconds)?;
        let native = loaded.initialize_with_paths(
            &plan.metadata,
            plan.hash_seed.into(),
            &plan.dependencies.paths,
        )?;
        native.timezone("UTC")?;
        for name in &plan.preloads {
            native.allow(name)?;
        }
        native.graph(&plan.dependencies.internal, &plan.dependencies.stdlib)?;
        native.compile(&plan.declaration.code, &plan.declaration.entry)?;
        native.seal()?;
        let mut budget = Budget::default();
        let cases = plan
            .inputs
            .cases
            .iter()
            .map(|case| {
                case.args
                    .iter()
                    .map(|value| Literal::from_json(value, &mut budget))
                    .collect()
            })
            .collect::<Result<Vec<Vec<_>>, Error>>()?;
        let types = plan.inputs.types.unwrap_or_else(|| {
            cases
                .first()
                .map(|args| args.iter().map(Literal::infer).collect())
                .unwrap_or_default()
        });
        let policy = Policy::new(types, plan.generation_seed)?;
        if cases.is_empty() && policy.types().is_empty() {
            return Err(unsupported(
                "Python requires explicit cases or generated input types",
            ));
        }
        Ok(Self {
            native,
            policy,
            cases,
            result_cases: plan
                .inputs
                .must_differ
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .collect(),
            sizes: plan.sizes,
            workload: plan.workload,
            batch: None,
            pending: None,
            completed: None,
            leaves: vec![],
            unresolved: false,
        })
    }
    fn prepare(&self, args: Vec<Literal>) -> Result<Prepared, Error> {
        let values = args
            .iter()
            .map(|value| value.materialize(&self.native))
            .collect::<Result<Vec<_>, _>>()?;
        Prepared::new(self.native.tuple(&values)?)
    }
    fn invoke(&mut self, prepared: &Prepared) -> Result<Invocation, Error> {
        let invocation = self.native.invoke(&prepared.args)?;
        self.unresolved |= matches!(
            invocation.exception.as_deref(),
            Some(
                "builtins.NameError"
                    | "builtins.UnboundLocalError"
                    | "builtins.AttributeError"
                    | "builtins.ImportError"
                    | "builtins.ModuleNotFoundError"
            )
        );
        Ok(invocation)
    }
    fn run(&mut self, prepared: Prepared) -> Result<Run, Error> {
        let invocation = self.invoke(&prepared)?;
        self.finish_run(prepared, invocation)
    }
    fn finish_run(&mut self, prepared: Prepared, invocation: Invocation) -> Result<Run, Error> {
        let ns = invocation.elapsed_ns;
        let guards_ns = invocation.guards_ns;
        let kind = if invocation.exception.is_some() {
            "throw"
        } else {
            "return"
        };
        let encoding_start = Instant::now();
        let (hash, retained) = prepared.complete(&invocation)?;
        // Do not carry a result or traceback into the next call/batch. Strong
        // snapshot anchors remain live through private GC and argument rehash.
        drop(invocation);
        self.native.release_invocation()?;
        let encoding_ns = nanoseconds(encoding_start)?;
        Ok(Run {
            hash,
            retained,
            ns,
            guards_ns,
            encoding_ns,
            kind,
        })
    }
    fn batch_args(
        &self,
        index: usize,
        batch: u32,
        call: u32,
        budget: &mut Budget,
    ) -> Result<Vec<Literal>, Error> {
        let size = *self
            .sizes
            .get(index)
            .ok_or_else(|| unsupported("invalid size index"))?;
        if self.workload || self.policy.types().is_empty() {
            if self.cases.is_empty() {
                return Err(unsupported("missing explicit Python inputs"));
            }
            let args = &self.cases[batch.wrapping_add(call) as usize % self.cases.len()];
            Self::charge(args, budget)?;
            return Ok(args.clone());
        }
        self.policy.batch(index, size, batch, call, budget)
    }
    fn charge(args: &[Literal], budget: &mut Budget) -> Result<(), Error> {
        fn value(input: &Literal, budget: &mut Budget) -> Result<(), Error> {
            budget.charge(32)?;
            match input {
                Literal::Integer(text) => budget.add_bytes(text.len())?,
                Literal::Text(text) => budget.add_bytes(text.len() * 2)?,
                Literal::Array(values) => {
                    for input in values {
                        value(input, budget)?;
                    }
                }
                Literal::Object(fields) => {
                    for (key, input) in fields {
                        budget.add_bytes(key.len() * 2)?;
                        value(input, budget)?;
                    }
                }
                _ => (),
            }
            Ok(())
        }
        budget.charge(32)?;
        for input in args {
            value(input, budget)?;
        }
        Ok(())
    }
    fn checked(
        &mut self,
        name: String,
        args: Vec<Literal>,
        phase: &mut CheckPhase,
        hash_result: bool,
    ) -> Result<Value, Error> {
        let prepared = self.prepare(args)?;
        let invocation = self.invoke(&prepared)?;
        let result = if hash_result && invocation.exception.is_none() {
            Some(result_hash(&invocation.value))
        } else {
            None
        };
        let run = self.finish_run(prepared, invocation)?;
        phase.retain(run.retained);
        let mut row =
            json!({"name":name,"kind":run.kind,"hash":run.hash,"preview":run.kind,"detail":null});
        if let Some(hash) = result {
            row["result_hash"] = Value::String(hash?);
        }
        Ok(row)
    }
    fn coverage_name(index: usize, coverage: &Coverage) -> String {
        let (kind, detail) = match coverage {
            Coverage::Array { length, .. } => ("nested-array", length.to_string()),
            Coverage::Sample { .. } => ("sample", "literal".into()),
            Coverage::Enum { .. } => ("enum", "literal".into()),
            Coverage::Pattern { branch, .. } => ("pattern", branch.to_string()),
            Coverage::Wrapper { branch, .. } => ("wrapper", (*branch).into()),
        };
        format!("{kind}:{index}:{detail}")
    }
    fn check(&mut self) -> Result<Value, Error> {
        let mut checks = vec![];
        let mut phase = CheckPhase::default();
        let mut budget = Budget::default();
        for zone in ["UTC", "America/New_York"] {
            self.native.timezone(zone)?;
            for index in 0..self.cases.len() {
                let args = self.cases[index].clone();
                Self::charge(&args, &mut budget)?;
                checks.push(self.checked(
                    format!("{zone}:explicit:{index}"),
                    args,
                    &mut phase,
                    self.result_cases.contains(&index),
                )?);
            }
            if !self.workload && !self.policy.types().is_empty() {
                for index in 0..33 {
                    let args = self.policy.generated(
                        Generation {
                            index,
                            size: 12,
                            edge: true,
                            ordinal: index,
                            record: true,
                            ..Generation::default()
                        },
                        &mut budget,
                    )?;
                    checks.push(self.checked(
                        format!("{zone}:edge:{index}"),
                        args,
                        &mut phase,
                        false,
                    )?);
                }
                for index in 0..16 {
                    let args = self.policy.seeded(index, &mut budget)?;
                    checks.push(self.checked(
                        format!("{zone}:seeded:{index}"),
                        args,
                        &mut phase,
                        false,
                    )?);
                }
                for index in 0..self.policy.coverage.len() {
                    let name = Self::coverage_name(index, &self.policy.coverage[index]);
                    let args = self.policy.generated(
                        Generation {
                            index: index as u32,
                            size: 4,
                            coverage: Some(index),
                            ordinal: index as u32,
                            record: true,
                            ..Generation::default()
                        },
                        &mut budget,
                    )?;
                    checks.push(self.checked(format!("{zone}:{name}"), args, &mut phase, false)?);
                }
            }
            std::mem::take(&mut phase).finish(&self.native)?;
        }
        self.native.timezone("UTC")?;
        for index in 0..self.sizes.len() {
            let args = self.batch_args(index, 0, 0, &mut budget)?;
            checks.push(self.checked(
                format!("size:{}", self.sizes[index]),
                args,
                &mut phase,
                false,
            )?);
        }
        phase.finish(&self.native)?;
        Ok(
            json!({"checks":checks,"input_types":self.policy.types(),"scaling":self.policy.scaling()}),
        )
    }
    fn diagnostic_args(&self, name: &str, budget: &mut Budget) -> Result<Vec<Literal>, Error> {
        let parts = name.split(':').collect::<Vec<_>>();
        let number = |part: usize| {
            parts
                .get(part)
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| unsupported("invalid diagnostic case"))
        };
        if parts.first() == Some(&"timed") && parts.len() == 4 {
            return self.batch_args(number(1)? as usize, number(2)?, number(3)?, budget);
        }
        if parts.first() == Some(&"size") && parts.len() == 2 {
            let size = number(1)?;
            let index = self
                .sizes
                .iter()
                .position(|value| *value == size)
                .ok_or_else(|| unsupported("unknown diagnostic size"))?;
            return self.batch_args(index, 0, 0, budget);
        }
        let zone = parts
            .first()
            .copied()
            .ok_or_else(|| unsupported("missing diagnostic context"))?;
        self.native.timezone(zone)?;
        let index = number(2)?;
        match parts.get(1).copied() {
            Some("explicit") => {
                let args = self
                    .cases
                    .get(index as usize)
                    .ok_or_else(|| unsupported("unknown explicit diagnostic case"))?;
                Self::charge(args, budget)?;
                Ok(args.clone())
            }
            Some("edge") if index < 33 => self.policy.generated(
                Generation {
                    index,
                    size: 12,
                    edge: true,
                    ordinal: index,
                    ..Generation::default()
                },
                budget,
            ),
            Some("seeded") if index < 16 => self.policy.seeded(index, budget),
            Some("nested-array" | "sample" | "pattern" | "enum" | "wrapper") => {
                let coverage = self
                    .policy
                    .coverage
                    .get(index as usize)
                    .ok_or_else(|| unsupported("unknown diagnostic coverage"))?;
                if Self::coverage_name(index as usize, coverage) != parts[1..].join(":") {
                    return Err(unsupported("diagnostic coverage does not match"));
                }
                self.policy.generated(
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
            _ => Err(unsupported("unknown diagnostic case")),
        }
    }
    fn dispatch(&mut self, request: &Value) -> Result<Value, Error> {
        let op = request["op"]
            .as_str()
            .ok_or_else(|| unsupported("missing worker operation"))?;
        if self.completed.is_some() && op != "batch_result" {
            return Err(unsupported("pending batch result"));
        }
        let number = |field: &str, maximum: u64| -> Result<usize, Error> {
            request[field]
                .as_u64()
                .filter(|number| *number <= maximum)
                .map(|number| number as usize)
                .ok_or_else(|| unsupported(format!("invalid worker {field}")))
        };
        match op {
            "check" => self.check(),
            "prepare" => {
                if self.pending.is_some() {
                    return Err(unsupported("pending invocation"));
                }
                if let Some(previous) = self.batch.take() {
                    previous.phase.finish(&self.native)?;
                }
                let index = number("index", 2)?;
                let batch = number("batch", u32::MAX.into())? as u32;
                let count = number("count", 65536)?;
                if count == 0 {
                    return Err(unsupported("empty prepared batch"));
                }
                let mut budget = Budget::default();
                let mut inputs = Vec::with_capacity(count);
                for call in 0..count {
                    let args = self.batch_args(index, batch, call as u32, &mut budget)?;
                    inputs.push(Some(self.prepare(args)?));
                }
                self.batch = Some(Batch {
                    inputs,
                    next: 0,
                    phase: CheckPhase::default(),
                });
                Ok(json!({"prepared":true}))
            }
            "oracle" => {
                let index = number("index", 2)?;
                let batch = number("batch", u32::MAX.into())? as u32;
                let count = number("count", 65536)?;
                let mut hashes = vec![];
                let mut phase = CheckPhase::default();
                let mut budget = Budget::default();
                for call in 0..count {
                    let args = self.batch_args(index, batch, call as u32, &mut budget)?;
                    let prepared = self.prepare(args)?;
                    let run = self.run(prepared)?;
                    hashes.push(run.hash);
                    phase.retain(run.retained);
                }
                phase.finish(&self.native)?;
                Ok(json!({"hashes":hashes}))
            }
            "native_sample" => {
                let mut batch = self
                    .batch
                    .take()
                    .ok_or_else(|| unsupported("sample not prepared"))?;
                if batch.next != 0 || self.pending.is_some() {
                    return Err(unsupported("invalid sample order"));
                }
                let started = Instant::now();
                let count = batch.inputs.len();
                let mut ns = 0u64;
                // Guard, immediate outcome hashing, private GC/retained rehash.
                let mut phases_ns = [0u64; 3];
                let mut hashes = Vec::with_capacity(count);
                for prepared in batch.inputs {
                    let run =
                        self.run(prepared.ok_or_else(|| unsupported("reused sample input"))?)?;
                    ns = ns
                        .checked_add(run.ns)
                        .ok_or_else(|| unsupported("invocation interval overflow"))?;
                    phases_ns[0] = phases_ns[0]
                        .checked_add(run.guards_ns)
                        .ok_or_else(|| unsupported("trusted guard interval overflow"))?;
                    phases_ns[1] = phases_ns[1]
                        .checked_add(run.encoding_ns)
                        .ok_or_else(|| unsupported("trusted encoding interval overflow"))?;
                    hashes.push(run.hash);
                    batch.phase.retain(run.retained);
                }
                let finalization_start = Instant::now();
                batch.phase.finish(&self.native)?;
                phases_ns[2] = nanoseconds(finalization_start)?;
                self.completed = Some(hashes);
                // Fixed-size timing reply: hashes are fetched outside the parent clock.
                Ok(json!({"us":ns as f64/1000.0/count as f64,
                    "total_ns":nanoseconds(started)?,"phases_ns":phases_ns}))
            }
            "batch_result" => {
                let hashes = self
                    .completed
                    .take()
                    .ok_or_else(|| unsupported("missing completed batch"))?;
                Ok(json!({"hashes":hashes}))
            }
            "call" => {
                let call = number("call", 65535)?;
                let batch = self
                    .batch
                    .as_mut()
                    .ok_or_else(|| unsupported("call not prepared"))?;
                if self.pending.is_some() || batch.next != call {
                    return Err(unsupported("invalid call order"));
                }
                let prepared = batch
                    .inputs
                    .get_mut(call)
                    .and_then(Option::take)
                    .ok_or_else(|| unsupported("missing call input"))?;
                let invocation = self.invoke(&prepared)?;
                let us = invocation.elapsed_ns as f64 / 1000.0;
                self.pending = Some(Pending {
                    prepared,
                    invocation,
                });
                Ok(json!({"us":us}))
            }
            "result" => {
                let call = number("call", 65535)?;
                let pending = self
                    .pending
                    .take()
                    .ok_or_else(|| unsupported("missing pending result"))?;
                let batch = self
                    .batch
                    .as_mut()
                    .ok_or_else(|| unsupported("missing prepared batch"))?;
                if batch.next != call {
                    return Err(unsupported("invalid result order"));
                }
                let (hash, retained) = pending.prepared.complete(&pending.invocation)?;
                drop(pending.invocation);
                self.native.release_invocation()?;
                batch.phase.retain(retained);
                batch.next += 1;
                if batch.next == batch.inputs.len() {
                    self.batch.take().unwrap().phase.finish(&self.native)?;
                }
                Ok(json!({"hash":hash}))
            }
            "diagnose" => {
                let name = request["name"]
                    .as_str()
                    .filter(|name| name.len() <= 100)
                    .ok_or_else(|| unsupported("invalid diagnostic name"))?;
                let args = self.diagnostic_args(name, &mut Budget::default())?;
                let prepared = self.prepare(args)?;
                let run = self.run(prepared)?;
                let mut phase = CheckPhase::default();
                phase.retain(run.retained);
                phase.finish(&self.native)?;
                self.native.timezone("UTC")?;
                self.leaves = vec![
                    json!({"path":"$.arguments","value":run.hash.arguments}),
                    json!({"path":"$.outcome","value":run.hash.outcome}),
                ];
                Ok(json!({"length":self.leaves.len()}))
            }
            "inspect" => {
                let prefix = number("prefix", 65536)?;
                let leaf = number("leaf", 65536)?;
                let bytes = serde_json::to_vec(&self.leaves[..prefix.min(self.leaves.len())])
                    .map_err(|error| Error::internal("encode diagnostics", error))?;
                Ok(
                    json!({"hash":format!("{:x}",Sha256::digest(bytes)),"leaf":self.leaves.get(leaf)}),
                )
            }
            _ => Err(unsupported("unknown worker operation")),
        }
    }
}
fn emit(value: &Value) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| Error::internal("encode Python worker reply", error))?;
    if bytes.len() > MAX_FRAME {
        return Err(unsupported("Python worker response exceeded 8 MiB"));
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&bytes)
        .and_then(|_| out.write_all(b"\n"))
        .and_then(|_| out.flush())
        .map_err(|error| Error::internal("write Python worker reply", error))
}
pub(crate) fn run(path: PathBuf) -> Result<(), Error> {
    let file = std::fs::File::open(path)
        .map_err(|error| Error::internal("read Python worker plan", error))?;
    let mut bytes = vec![];
    file.take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| Error::internal("read Python worker plan", error))?;
    if bytes.len() > MAX_FRAME {
        return Err(unsupported("Python worker plan exceeded 8 MiB"));
    }
    let plan: Plan = serde_json::from_slice(&bytes)
        .map_err(|error| Error::internal("invalid Python worker plan", error))?;
    let mut driver = Driver::open(plan)?;
    emit(&json!({"ready":true,"interpreter_settings":driver.native.settings()?}))?;
    let mut input = std::io::stdin().lock();
    loop {
        let mut bytes = vec![];
        let read = input
            .by_ref()
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .map_err(|error| Error::internal("read Python worker request", error))?;
        if read == 0 {
            return Ok(());
        }
        if bytes.len() > MAX_FRAME {
            return Err(unsupported("Python worker request exceeded 8 MiB"));
        }
        let request: Value = serde_json::from_slice(&bytes)
            .map_err(|error| Error::internal("invalid Python worker request", error))?;
        if request["nonce"].as_str().is_none_or(|nonce| {
            nonce.len() != 32
                || !nonce
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err(unsupported("invalid Python worker nonce"));
        }
        let result = driver.dispatch(&request);
        let failed = result.is_err();
        let mut response = match result {
            Ok(value) => value,
            Err(error) => json!({"error":error.to_string()}),
        };
        response["nonce"] = request["nonce"].clone();
        response["op"] = request["op"].clone();
        response["violation"] = Value::Null;
        response["unresolved_name"] = json!(driver.unresolved);
        emit(&response)?;
        if failed {
            return Ok(());
        }
    }
}
