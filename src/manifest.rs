use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, ExitCode};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Additive opt-out and narrow rule preconditions.
    #[serde(default)]
    pub known_fixes: crate::known_fixes::Options,
    pub postgres: Option<crate::sql::PostgresOptions>,
    pub python: Option<crate::python::Options>,
    pub sqlite: Option<crate::sqlite::options::Options>,
    pub version: u32,
    pub language: String,
    pub runtime: Option<Runtime>,
    pub original: Original,
    pub candidates: Vec<Candidate>,
    pub inputs: Inputs,
    #[serde(default)]
    pub workload: Vec<Workload>,
    #[serde(default)]
    pub thresholds: Thresholds,
    /// Optional, bounded execution limits; defaults keep earlier behavior.
    pub limits: Option<Limits>,
    pub repo: Option<std::path::PathBuf>,
    #[serde(default)]
    pub link_readonly: Vec<std::path::PathBuf>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub mocks: Vec<Mock>,
    #[serde(default)]
    pub imports: std::collections::BTreeMap<String, std::collections::BTreeMap<String, Value>>,
}

/// Explicit per-request sandbox timeout. It bounds each request to the
/// original and every candidate alike; the shared evaluation budget still
/// bounds the whole run.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub request_timeout_ms: Option<u64>,
}

/// Allowed `limits.request_timeout_ms` values (1 s to 60 s).
pub const REQUEST_TIMEOUT_MS_MIN: u64 = 1_000;
pub const REQUEST_TIMEOUT_MS_MAX: u64 = 60_000;
/// Defaults when `limits.request_timeout_ms` is omitted.
pub const QUICK_REQUEST_TIMEOUT_MS: u64 = 2_000;
pub const PRECISE_REQUEST_TIMEOUT_MS: u64 = 5_000;
/// Shared evaluation budgets; a request can never outlast them.
pub const QUICK_BUDGET_MS: u64 = 8_000;
pub const PRECISE_BUDGET_MS: u64 = 60_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub node: Option<String>,
    pub postgres: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Original {
    pub code: String,
    pub entry: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub id: String,
    pub code: String,
    pub source: Source,
    #[serde(skip)]
    pub(crate) sql_pack: bool,
    #[serde(skip)]
    pub(crate) sql_keyset: Option<crate::known_fixes::KeysetPreconditions>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Agent,
    KnownFix,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inputs {
    pub cases: Vec<TestCase>,
    #[serde(
        default,
        deserialize_with = "deserialize_must_differ",
        skip_serializing_if = "Option::is_none"
    )]
    pub must_differ: Option<Vec<[usize; 2]>>,
    pub generated_sizes: Option<Vec<u64>>,
    pub types: Option<Vec<TypeDescription>>,
    pub seed: Option<u32>,
}

fn deserialize_must_differ<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<[usize; 2]>>, D::Error> {
    Vec::deserialize(deserializer)
        .map(Some)
        .map_err(|e| serde::de::Error::custom(format!("inputs.must_differ: {e}")))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TestCase {
    pub name: Option<String>,
    pub args: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    pub name: String,
    pub cases: Vec<TestCase>,
}

/// A deliberately small recursive, strict generator schema (v1 additive extension).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum TypeDescription {
    Number {
        #[serde(default)]
        domain: NumberDomain,
    },
    String {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        samples: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "scale_marker"
        )]
        scale: Option<bool>,
    },
    Boolean {},
    Null {},
    Undefined {},
    Date {},
    Enum {
        values: Vec<Value>,
    },
    Array {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unique_by: Vec<String>,
        #[serde(alias = "of")]
        items: Box<TypeDescription>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "scale_marker"
        )]
        scale: Option<bool>,
    },
    Nullable {
        of: Box<TypeDescription>,
    },
    Optional {
        of: Box<TypeDescription>,
    },
    Object {
        fields: std::collections::BTreeMap<String, TypeDescription>,
    },
}

// Omission is the default; an explicitly supplied marker must be boolean.
fn scale_marker<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

/// A caller-claimed generator precondition, not a guarantee about real inputs.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberDomain {
    #[default]
    Any,
    Finite,
    Integer,
}

impl TypeDescription {
    fn validate_placement(
        &self,
        field: bool,
        inside_array: bool,
        marked: &mut usize,
    ) -> Result<(), Error> {
        match self {
            Self::Array {
                items,
                scale,
                unique_by,
            } => {
                if !unique_by.is_empty() {
                    let Self::Object { fields } = &**items else {
                        return Err(Error::invalid("unique_by requires object array items"));
                    };
                    let mut seen = HashSet::new();
                    for name in unique_by {
                        if !seen.insert(name) || !fields.contains_key(name) {
                            return Err(Error::invalid(
                                "unique_by names an unknown or duplicate field",
                            ));
                        }
                    }
                }
                if *scale == Some(true) {
                    *marked += 1;
                    if inside_array {
                        return Err(Error::invalid("scale:true cannot be inside an array"));
                    }
                }
                items.validate_placement(false, true, marked)?;
            }
            Self::String {
                scale,
                samples,
                pattern,
            } => {
                if samples.len() > 64 || samples.iter().any(|s| s.len() > 65536) {
                    return Err(Error::invalid(
                        "string samples: at most 64 strings of <=65536 bytes",
                    ));
                }
                if let Some(p) = pattern {
                    let compiled = crate::string_pattern::compile(p)?;
                    // Identical literals need only one validation per type.
                    if samples
                        .iter()
                        .collect::<HashSet<_>>()
                        .into_iter()
                        .any(|s| !crate::string_pattern::matches(&compiled, s))
                    {
                        return Err(Error::invalid("string sample does not match pattern"));
                    }
                }
                if *scale == Some(true) {
                    *marked += 1;
                    if inside_array {
                        return Err(Error::invalid("scale:true cannot be inside an array"));
                    }
                }
            }
            Self::Enum { values } => {
                if values.is_empty()
                    || values.len() > 256
                    || values.iter().any(|v| !v.is_string() && !v.is_number())
                    || values
                        .iter()
                        .any(|v| v.is_string() != values[0].is_string())
                    || values.iter().collect::<HashSet<_>>().len() != values.len()
                {
                    return Err(Error::invalid(
                        "enum requires 1..256 distinct string values or numeric values",
                    ));
                }
            }
            Self::Optional { of } => {
                if !field {
                    return Err(Error::invalid(
                        "optional is only supported on object fields (possibly wrapped)",
                    ));
                }
                of.validate_placement(field, inside_array, marked)?;
            }
            Self::Nullable { of } => of.validate_placement(field, inside_array, marked)?,
            Self::Object { fields } => {
                for t in fields.values() {
                    t.validate_placement(true, inside_array, marked)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    fn validate_shape(&self, depth: usize, nodes: &mut usize) -> Result<(), Error> {
        *nodes += 1;
        if depth > 5 || *nodes > 128 {
            return Err(Error::invalid(
                "generator types are capped at depth 5 and 128 nodes",
            ));
        }
        match self {
            Self::Array { items, .. }
            | Self::Nullable { of: items }
            | Self::Optional { of: items } => items.validate_shape(depth + 1, nodes)?,
            Self::Object { fields } => {
                for t in fields.values() {
                    t.validate_shape(depth + 1, nodes)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mock {
    pub batch_of: Option<String>,
    #[serde(default)]
    pub delay_ms: u32,
    pub name: String,
    #[serde(default)]
    pub returns: Value,
    #[serde(default)]
    pub asynchronous: bool,
}

pub const MIN_RELATIVE_GAIN: f64 = 0.10;
pub const MIN_ABSOLUTE_GAIN_US: f64 = 1.0;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    pub min_relative_gain: f64,
    pub min_absolute_gain_us: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_relative_gain: MIN_RELATIVE_GAIN,
            min_absolute_gain_us: MIN_ABSOLUTE_GAIN_US,
        }
    }
}

impl Thresholds {
    pub fn is_valid(self) -> bool {
        self.min_relative_gain.is_finite()
            && (MIN_RELATIVE_GAIN..=1.0).contains(&self.min_relative_gain)
            && self.min_absolute_gain_us.is_finite()
            && self.min_absolute_gain_us >= MIN_ABSOLUTE_GAIN_US
    }
}

#[derive(Clone)]
pub struct ParsedManifest {
    pub(crate) active_workload: bool,
    pub manifest: Manifest,
    pub code_files: Vec<crate::code_file::Record>,
    pub formatting: Vec<crate::execution::Formatting>,
    pub resolved_packages: crate::packages::Resolution,
    pub hash: String,
    pub generation_seed: u32,
    pub known_fix_rules: Vec<crate::known_fixes::RuleReport>,
    /// Content digest of the SQLite template the run measured; patch emission
    /// refuses when the template no longer matches it.
    pub sqlite_template_digest: Option<[u8; 32]>,
}

pub fn parse(input: &[u8]) -> Result<ParsedManifest, Error> {
    let base =
        std::env::current_dir().map_err(|e| Error::internal("cannot resolve manifest base", e))?;
    parse_with_base(input, &base)
}

pub fn parse_with_base(input: &[u8], base: &std::path::Path) -> Result<ParsedManifest, Error> {
    let mut value = crate::json_input::parse(input)?;
    if matches!(value["language"].as_str(), Some("sql" | "sqlite"))
        && value["inputs"].get("must_differ").is_some()
    {
        return Err(Error::invalid(
            "inputs.must_differ is not supported for SQL or SQLite",
        ));
    }
    // Validate typed SQLite inputs and refused fields before code files are
    // resolved, so SQLite never enters a JS or PostgreSQL source path.
    if value["language"] == "sqlite" {
        validate_sqlite_raw(&value)?;
    }
    let code_files = crate::code_file::resolve(&mut value, base)?;
    let mut manifest: Manifest = serde_json::from_value(value.clone())
        .map_err(|e| Error::invalid(format!("invalid manifest: {e}")))?;
    manifest.validate()?;
    if let Some(python) = &mut manifest.python
        && python.interpreter.is_relative()
        && python.interpreter.components().count() > 1
    {
        let directory = if base.is_absolute() {
            base.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| Error::internal("resolve manifest directory", e))?
                .join(base)
        };
        python.interpreter = directory.join(&python.interpreter);
    }
    if let Some(sqlite) = &mut manifest.sqlite
        && sqlite.template.is_relative()
    {
        let directory = if base.is_absolute() {
            base.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| Error::internal("resolve manifest directory", e))?
                .join(base)
        };
        sqlite.template = directory.join(&sqlite.template);
    }
    // Hash explicit fields, not defaults added by deserialization. Configuration
    // is canonical; Python literal dictionary order is part of the input.
    let hash_value = if code_files.is_empty() {
        value.clone()
    } else {
        serde_json::json!({"manifest":value,"code_files":code_files})
    };
    let native_exact = matches!(manifest.language.as_str(), "python" | "sqlite");
    let canonical = crate::json_input::canonical(&hash_value, native_exact)?;
    let generation_seed = shared_generation_seed(&value, &manifest.language, manifest.inputs.seed)?;
    Ok(ParsedManifest {
        active_workload: false,
        manifest,
        code_files,
        formatting: Vec::new(),
        resolved_packages: Default::default(),
        known_fix_rules: Vec::new(),
        sqlite_template_digest: None,
        generation_seed,
        hash: format!("{:x}", Sha256::digest(canonical)),
    })
}

// Preserve the legacy shared seed derivation for other languages; SQLite adds
// its own parameter/template options to identity, without claiming database
// contents before the snapshot stage.
pub(crate) fn shared_generation_seed(
    value: &Value,
    language: &str,
    explicit: Option<u32>,
) -> Result<u32, Error> {
    let mut fields = serde_json::json!({"original":value["original"],"inputs":value["inputs"],"mocks":value.get("mocks").cloned().unwrap_or(serde_json::json!([]))});
    if language == "sqlite" {
        fields["sqlite"] = value["sqlite"].clone();
    }
    let hash = Sha256::digest(crate::json_input::canonical(
        &fields,
        matches!(language, "python" | "sqlite"),
    )?);
    Ok(explicit.unwrap_or(u32::from_be_bytes(hash[..4].try_into().unwrap())))
}

// Raw SQLite validation deliberately precedes source-file resolution: until the
// backend is connected, even a valid manifest exits unsupported rather than
// being interpreted as a JS function or a PostgreSQL query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSqliteManifest {
    version: u32,
    language: String,
    sqlite: crate::sqlite::options::Options,
    original: RawSqliteOriginal,
    candidates: Vec<RawSqliteCandidate>,
    inputs: Inputs,
    #[serde(default)]
    workload: Vec<Workload>,
    #[serde(default)]
    thresholds: Thresholds,
    limits: Option<Limits>,
    #[serde(default)]
    known_fixes: crate::known_fixes::Options,
    postgres: Option<Value>,
    python: Option<Value>,
    runtime: Option<Value>,
    repo: Option<Value>,
    #[serde(default)]
    link_readonly: Vec<Value>,
    #[serde(default)]
    packages: Vec<Value>,
    #[serde(default)]
    mocks: Vec<Value>,
    #[serde(default)]
    imports: std::collections::BTreeMap<String, Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSqliteOriginal {
    code: Option<String>,
    code_file: Option<crate::code_file::Range>,
    entry: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSqliteCandidate {
    id: String,
    code: Option<String>,
    code_file: Option<crate::code_file::Range>,
    source: Source,
}
fn validate_sqlite_source(
    code: Option<&String>,
    file: Option<&crate::code_file::Range>,
) -> Result<(), Error> {
    match (code, file) {
        (Some(code), None) if !code.trim().is_empty() => Ok(()),
        (None, Some(file))
            if !file.path.as_os_str().is_empty()
                && file.start_line > 0
                && file.end_line >= file.start_line =>
        {
            Ok(())
        }
        _ => Err(Error::invalid(
            "SQLite variant requires exactly one nonempty code or valid code_file range",
        )),
    }
}
fn validate_sqlite_raw(value: &Value) -> Result<(), Error> {
    let raw: RawSqliteManifest = serde_json::from_value(value.clone())
        .map_err(|e| Error::invalid(format!("invalid SQLite manifest: {e}")))?;
    if raw.version != 1 || raw.language != "sqlite" {
        return Err(Error::invalid(
            "SQLite manifest requires version 1 and language:sqlite",
        ));
    }
    if raw.postgres.is_some()
        || raw.python.is_some()
        || raw.runtime.is_some()
        || raw.repo.is_some()
        || !raw.link_readonly.is_empty()
        || !raw.packages.is_empty()
        || !raw.mocks.is_empty()
        || !raw.imports.is_empty()
    {
        return Err(Error::invalid(
            "SQLite does not accept PostgreSQL, Python, JS runtime, repository, packages or mocks",
        ));
    }
    if raw.original.entry.is_some() {
        return Err(Error::invalid("SQLite original must not specify entry"));
    }
    validate_sqlite_source(raw.original.code.as_ref(), raw.original.code_file.as_ref())?;
    let mut ids = HashSet::new();
    for candidate in &raw.candidates {
        if candidate.id.trim().is_empty()
            || candidate.id == "original"
            || !ids.insert(&candidate.id)
        {
            return Err(Error::invalid("invalid or duplicate SQLite candidate id"));
        }
        validate_sqlite_source(candidate.code.as_ref(), candidate.code_file.as_ref())?;
        let _ = &candidate.source;
    }
    if !raw.thresholds.is_valid() {
        return Err(Error::invalid(
            "SQLite thresholds cannot weaken the shared gain floors",
        ));
    }
    validate_limits(raw.limits.as_ref(), &raw.language)?;
    raw.known_fixes.validate()?;
    if !raw.known_fixes.unique_keys.is_empty() || !raw.known_fixes.disabled_rules.is_empty() {
        return Err(Error::invalid(
            "PostgreSQL-specific known-fix options do not apply to SQLite",
        ));
    }
    if raw.inputs.types.is_some() || raw.inputs.generated_sizes.is_some() {
        return Err(Error::invalid(
            "SQLite uses sqlite.parameters and a fixed template, not inputs.types/generated_sizes",
        ));
    }
    raw.sqlite.validate().map_err(Error::invalid)?;
    let cases = raw
        .inputs
        .cases
        .iter()
        .map(|c| c.args.clone())
        .collect::<Vec<_>>();
    raw.sqlite.decode_cases(&cases).map_err(Error::invalid)?;
    crate::workload::validate(&raw.workload)?;
    for set in &raw.workload {
        let cases = set.cases.iter().map(|c| c.args.clone()).collect::<Vec<_>>();
        raw.sqlite.decode_cases(&cases).map_err(Error::invalid)?;
    }
    Ok(())
}

fn validate_limits(limits: Option<&Limits>, language: &str) -> Result<(), Error> {
    let Some(ms) = limits.and_then(|l| l.request_timeout_ms) else {
        return Ok(());
    };
    if language == "sql" {
        return Err(Error::invalid(
            "limits.request_timeout_ms applies to ts, js, python and sqlite; PostgreSQL SQL uses postgres.statement_timeout_ms",
        ));
    }
    if !(REQUEST_TIMEOUT_MS_MIN..=REQUEST_TIMEOUT_MS_MAX).contains(&ms) {
        return Err(Error::invalid(format!(
            "limits.request_timeout_ms must be {REQUEST_TIMEOUT_MS_MIN}..={REQUEST_TIMEOUT_MS_MAX} (1 s to 60 s), got {ms}"
        )));
    }
    Ok(())
}

impl Manifest {
    /// The configured per-request timeout, if any.
    pub fn configured_request_timeout_ms(&self) -> Option<u64> {
        self.limits.as_ref().and_then(|l| l.request_timeout_ms)
    }
    /// Effective per-request sandbox timeout for a mode. Omitted: 2 s quick,
    /// 5 s precise. Configured: the same value in both modes, except quick
    /// clamps it to the 8 s quick budget.
    pub fn request_timeout_ms(&self, mode: crate::Mode) -> u64 {
        match (self.configured_request_timeout_ms(), mode) {
            (None, crate::Mode::Quick) => QUICK_REQUEST_TIMEOUT_MS,
            (None, crate::Mode::Precise) => PRECISE_REQUEST_TIMEOUT_MS,
            (Some(ms), crate::Mode::Quick) => ms.min(QUICK_BUDGET_MS),
            (Some(ms), crate::Mode::Precise) => ms,
        }
    }
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(pairs) = &self.inputs.must_differ {
            if matches!(self.language.as_str(), "sql" | "sqlite") {
                return Err(Error::invalid(
                    "inputs.must_differ is not supported for SQL or SQLite",
                ));
            }
            if pairs.len() > 128 {
                return Err(Error::invalid(
                    "inputs.must_differ accepts at most 128 pairs",
                ));
            }
            for [left, right] in pairs {
                if left == right
                    || *left >= self.inputs.cases.len()
                    || *right >= self.inputs.cases.len()
                {
                    return Err(Error::invalid(
                        "inputs.must_differ pairs require distinct valid explicit-case indexes",
                    ));
                }
            }
        }
        crate::workload::validate(&self.workload)?;
        validate_limits(self.limits.as_ref(), &self.language)?;
        if self.sqlite.is_some() != (self.language == "sqlite") {
            return Err(Error::invalid(
                "SQLite requires sqlite.template, and sqlite options require language:sqlite",
            ));
        }
        if let Some(sqlite) = &self.sqlite {
            sqlite.validate().map_err(Error::invalid)?;
        }
        if let Some(python) = &self.python {
            if self.language != "python" {
                return Err(Error::invalid("python options require language:python"));
            }
            if python.interpreter.as_os_str().is_empty() {
                return Err(Error::invalid("python.interpreter must not be empty"));
            }
        }
        crate::readonly_links::validate_paths(&self.link_readonly)?;
        if self.language == "sql" && !self.link_readonly.is_empty() {
            return Err(Error::invalid(
                "link_readonly applies to TS/JS repository tools, not SQL",
            ));
        }
        crate::packages::validate_names(&self.packages, &self.language)?;
        if self.imports.len() > 32
            || (self.language == "sql" && !self.imports.is_empty())
            || serde_json::to_vec(&self.imports).unwrap().len() > 65536
        {
            return Err(Error::invalid(
                "imports supports at most 32 TS/JS virtual modules and 64 KiB",
            ));
        }
        for (module, exports) in &self.imports {
            if !module.starts_with("./")
                || module.len() > 128
                || module[2..].split('/').any(|p| {
                    p.is_empty()
                        || p == "."
                        || p == ".."
                        || !p
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
                })
                || exports.is_empty()
            {
                return Err(Error::invalid(
                    "virtual imports require exact ./module names and named enum exports",
                ));
            }
            for (name, value) in exports {
                if !is_identifier(name)
                    || ["__proto__", "constructor", "prototype"].contains(&name.as_str())
                    || value.as_object().is_none_or(|v| {
                        v.is_empty()
                            || v.len() > 256
                            || v.keys().any(|key| {
                                ["__proto__", "constructor", "prototype"].contains(&key.as_str())
                            })
                            || v.values().any(|v| !v.is_string() && !v.is_number())
                    })
                {
                    return Err(Error::invalid(
                        "virtual import exports must be named string/numeric enum objects",
                    ));
                }
            }
        }
        if let Some(pg) = &self.postgres {
            if self.language != "sql" {
                return Err(Error::invalid("postgres is only valid for SQL"));
            }
            pg.validate(&self.inputs)?;
            for set in &self.workload {
                let mut real = self.inputs.clone();
                real.cases = set.cases.clone();
                pg.validate(&real)?;
            }
        }
        if self.repo.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
            return Err(Error::invalid("repo path must not be empty"));
        }
        if self.mocks.len() > 8 {
            return Err(Error::invalid("at most 8 mocks are supported"));
        }
        if let Some(types) = &self.inputs.types {
            let mut nodes = 0;
            let mut marked = 0;
            for t in types {
                t.validate_shape(0, &mut nodes)?;
                t.validate_placement(false, false, &mut marked)?;
            }
            if marked > 1 {
                return Err(Error::invalid(
                    "at most one scale:true collection is supported",
                ));
            }
        }
        if self.version != 1 {
            return Err(Error::invalid("manifest version must be 1"));
        }
        if !matches!(
            self.language.as_str(),
            "ts" | "js" | "sql" | "python" | "sqlite"
        ) {
            return Err(Error::new(
                ExitCode::Unsupported,
                "language not supported in v1 (expected ts, js, sql, python, or sqlite)",
            ));
        }
        if self.language == "python" {
            if self.python.is_none() {
                return Err(Error::invalid(
                    "language:python requires python.interpreter",
                ));
            }
            if self.postgres.is_some() {
                return Err(Error::invalid("postgres options require language:sql"));
            }
            if !self.mocks.is_empty() || !self.imports.is_empty() || !self.link_readonly.is_empty()
            {
                return Err(Error::new(
                    ExitCode::Unsupported,
                    "Python does not support JS mocks, virtual imports, or dependency links",
                ));
            }
        }
        if !self.thresholds.is_valid() {
            return Err(Error::invalid(
                "thresholds require min_relative_gain in [0.10, 1] and min_absolute_gain_us >= 1 microsecond",
            ));
        }
        if self.language == "sqlite" {
            if self.postgres.is_some()
                || self.python.is_some()
                || self.runtime.is_some()
                || self.repo.is_some()
                || !self.mocks.is_empty()
                || !self.imports.is_empty()
                || !self.packages.is_empty()
                || !self.link_readonly.is_empty()
                || self.original.entry.is_some()
                || self.inputs.types.is_some()
                || self.inputs.generated_sizes.is_some()
            {
                return Err(Error::invalid(
                    "SQLite accepts only sqlite options, SQL text, cases and workloads",
                ));
            }
        } else if self.language == "sql" {
            if self.postgres.is_none() {
                return Err(Error::invalid("SQL requires a postgres section"));
            }
            if self.repo.is_some() || !self.mocks.is_empty() {
                return Err(Error::invalid("SQL does not support repo/mocks"));
            }
            if self.original.entry.is_some() {
                return Err(Error::invalid("SQL original must not specify entry"));
            }
        } else if !self.original.entry.as_deref().is_some_and(is_identifier) {
            return Err(Error::invalid(if self.language == "python" {
                "Python original.entry must be a simple function identifier"
            } else {
                "ts/js original.entry must be a simple function identifier"
            }));
        }
        if let Some(runtime) = &self.runtime {
            if runtime.node.as_ref().is_some_and(|s| s.trim().is_empty())
                || runtime
                    .postgres
                    .as_ref()
                    .is_some_and(|s| s.trim().is_empty())
            {
                return Err(Error::invalid("runtime version must not be empty"));
            }
            if (self.language == "python" && runtime.node.is_some())
                || (self.language == "sql" && runtime.node.is_some())
                || (self.language != "sql" && runtime.postgres.is_some())
            {
                return Err(Error::invalid("runtime does not match language"));
            }
        }
        if let Some(sizes) = &self.inputs.generated_sizes
            && (sizes.len() != 3 || sizes.contains(&0) || sizes.windows(2).any(|w| w[0] >= w[1]))
        {
            return Err(Error::invalid(
                "generated_sizes must contain three strictly increasing positive sizes",
            ));
        }
        if self.mocks.iter().any(|m| !is_identifier(&m.name)) {
            return Err(Error::invalid("mock names must be simple identifiers"));
        }
        let mut names = HashSet::new();
        if self.mocks.iter().any(|m| !names.insert(&m.name)) {
            return Err(Error::invalid("duplicate mock name"));
        }
        self.known_fixes.validate()?;
        for mock in &self.mocks {
            if mock.delay_ms > 5 || (mock.delay_ms > 0 && !mock.asynchronous) {
                return Err(Error::invalid(
                    "mock delay_ms requires asynchronous:true and is capped at 5ms",
                ));
            }
            if let Some(base) = &mock.batch_of {
                let target =
                    self.mocks.iter().find(|m| &m.name == base).ok_or_else(|| {
                        Error::invalid("batch_of must name an existing scalar mock")
                    })?;
                if mock.delay_ms != 0
                    || target.batch_of.is_some()
                    || !target.asynchronous
                    || !mock.asynchronous
                    || !mock.returns.is_null()
                {
                    return Err(Error::invalid(
                        "batch_of requires async scalar and batch mocks; batch returns/delay_ms must be omitted/null/0",
                    ));
                }
            }
        }
        self.validate_code(&self.original.code)?;
        let mut ids = HashSet::new();
        for candidate in &self.candidates {
            if candidate.id.trim().is_empty() || candidate.id == "original" {
                return Err(Error::invalid(
                    "candidate id must be nonempty and must not be 'original'",
                ));
            }
            if !ids.insert(&candidate.id) {
                return Err(Error::invalid("duplicate candidate id"));
            }
            self.validate_code(&candidate.code)?;
        }
        Ok(())
    }

    fn validate_code(&self, code: &str) -> Result<(), Error> {
        if code.trim().is_empty() {
            return Err(Error::invalid("code must not be empty"));
        }
        if matches!(self.language.as_str(), "ts" | "js") && looks_like_ui(code) {
            return Err(Error::new(
                ExitCode::Unsupported,
                "React/JSX/TSX UI code is not supported in v1",
            ));
        }
        Ok(())
    }
}

pub(crate) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

// Intentionally a heuristic, not a parser or security boundary (see docs).
pub(crate) fn looks_like_ui(code: &str) -> bool {
    let stripped = mask_literals_and_comments(code);
    let lower = stripped.to_ascii_lowercase();
    // React module strings disappear in the mask; inspect only real import/require
    // prefixes in the original at positions that are not comments or literals.
    let react_import = code.match_indices(['\'', '"']).any(|(i, quote)| {
        let tail = &code[i + 1..];
        stripped.as_bytes()[i] == code.as_bytes()[i]
            && tail.starts_with(&format!("react{quote}"))
            && {
                let mut start = i.saturating_sub(96);
                while !stripped.is_char_boundary(start) {
                    start += 1;
                }
                let prefix: String = stripped[start..i].split_whitespace().collect();
                prefix.ends_with("from")
                    || prefix.ends_with("import")
                    || prefix.ends_with("require(")
                    || prefix.ends_with("import(")
            }
    });
    react_import
        || ["react.", "reactdom", "<>"]
            .iter()
            .any(|marker| lower.contains(marker))
        || lower.split('>').any(|segment| {
            let Some((_, tag)) = segment.rsplit_once('<') else {
                return false;
            };
            if let Some(closing) = tag.strip_prefix('/') {
                let name = closing.trim_end();
                return name.starts_with(|c: char| c.is_ascii_alphabetic())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c));
            }
            tag.starts_with(|c: char| c.is_ascii_alphabetic()) && tag.trim_end().ends_with('/')
        })
}

// Preserve byte positions and ASCII syntax outside literals/comments. Templates
// are ignored as a whole, including interpolations; this is a UI hint, not a parser.
pub(crate) fn mask_literals_and_comments(code: &str) -> String {
    // Reuse range lexing for complete tokens. JSX and unfinished inline source
    // can be ambiguous to the JS lexer; keep the best-effort UI hint for those.
    if code.contains("${")
        && code.contains('`')
        && let Some(masked) = crate::source_lex::mask_js_with_quotes(code)
    {
        return masked;
    }
    mask_unparsed_literals_and_comments(code)
}
fn mask_unparsed_literals_and_comments(code: &str) -> String {
    let b = code.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if matches!(b[i], b'\'' | b'"' | b'`') {
            let q = b[i];
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' {
                    i = (i + 2).min(b.len());
                } else if b[i] == q {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            i += 2;
            while i < b.len() && !b[i..].starts_with(b"*/") {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else if b[i] == b'/' && regex_can_start(&out[..i]) {
            let mut j = i + 1;
            let mut class = false;
            let mut end = None;
            while j < b.len() && b[j] != b'\n' {
                match b[j] {
                    b'\\' => {
                        j = (j + 2).min(b.len());
                        continue;
                    }
                    b'[' => class = true,
                    b']' => class = false,
                    b'/' if !class => {
                        j += 1;
                        while j < b.len() && b[j].is_ascii_alphabetic() {
                            j += 1;
                        }
                        end = Some(j);
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(end) = end {
                i = end;
            } else {
                i += 1;
                continue;
            }
        } else {
            i += 1;
            continue;
        }
        out[start..i].fill(b' ');
        if matches!(b[start], b'\'' | b'"' | b'`') {
            out[start] = b[start];
        }
    }
    String::from_utf8(out).expect("masked ASCII or intact UTF-8")
}

// Bounded lexical hint, not a JS parser: distinguish division from a regex in
// common operand positions, respecting escapes and character classes above.
fn regex_can_start(prefix: &[u8]) -> bool {
    let prefix = &prefix[prefix.len().saturating_sub(32)..];
    let end = prefix
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(0, |i| i + 1);
    if end == 0 {
        return true;
    }
    if b"=(:,![{;?&|+~-*%^<>".contains(&prefix[end - 1]) {
        return true;
    }
    let start = prefix[..end]
        .iter()
        .rposition(|c| !c.is_ascii_alphanumeric() && *c != b'_' && *c != b'$')
        .map_or(0, |i| i + 1);
    [
        b"return".as_slice(),
        b"throw",
        b"case",
        b"yield",
        b"void",
        b"typeof",
        b"delete",
    ]
    .contains(&&prefix[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid() -> Value {
        json!({"version":1,"language":"js","original":{"code":"function f(x) { return x; }","entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[1]}]}})
    }

    fn parse_value(value: Value) -> Result<ParsedManifest, Error> {
        parse(&serde_json::to_vec(&value).unwrap())
    }

    #[test]
    fn request_timeout_limit_is_bounded_and_refused_for_postgres() {
        for ms in [1000, 5000, 60000] {
            let mut v = valid();
            v["limits"] = json!({"request_timeout_ms":ms});
            let parsed = parse_value(v).unwrap();
            assert_eq!(parsed.manifest.configured_request_timeout_ms(), Some(ms));
        }
        for ms in [
            json!(0),
            json!(999),
            json!(60001),
            json!(-1),
            json!(1.5),
            json!("5000"),
        ] {
            let mut v = valid();
            v["limits"] = json!({"request_timeout_ms":ms});
            assert_eq!(
                parse_value(v).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
        let mut v = valid();
        v["limits"] = json!({"call_timeout_ms":5000});
        assert_eq!(
            parse_value(v).err().unwrap().code,
            ExitCode::InvalidManifest
        );
        let mut v = valid();
        v["limits"] = json!({"request_timeout_ms":5000});
        v["language"] = json!("sql");
        let error = parse_value(v).err().unwrap();
        assert_eq!(error.code, ExitCode::InvalidManifest);
        assert!(
            error.message.contains("postgres.statement_timeout_ms"),
            "{}",
            error.message
        );
    }

    #[test]
    fn virtual_enum_exports_refuse_reserved_object_names() {
        for name in ["__proto__", "constructor", "prototype"] {
            for export in [true, false] {
                let mut v = valid();
                let mut exports = serde_json::Map::new();
                if export {
                    exports.insert(name.into(), json!({"A":"A"}));
                } else {
                    let mut members = serde_json::Map::new();
                    members.insert(name.into(), json!("A"));
                    exports.insert("Status".into(), Value::Object(members));
                }
                v["imports"] = json!({"./status":exports});
                assert_eq!(
                    parse_value(v).err().unwrap().code,
                    ExitCode::InvalidManifest
                );
            }
        }
    }
    #[test]
    fn input_contract_extensions_are_strict() {
        let mut v = valid();
        for bad in [
            json!({"type":"array","of":{"type":"object","fields":{"x":{"type":"number"}}},"unique_by":["missing"]}),
            json!({"type":"array","of":{"type":"number"},"unique_by":["x"]}),
            json!({"type":"enum","values":[]}),
            json!({"type":"enum","values":[1,"A"]}),
            json!({"type":"enum","values":[1,1]}),
            json!({"type":"enum","values":[true]}),
            json!({"type":"string","pattern":"(x)"}),
            json!({"type":"string","pattern":"[a-z]+","samples":["1"]}),
        ] {
            v["inputs"]["types"] = json!([bad]);
            assert!(parse_value(v.clone()).is_err(), "{v}");
        }
        v = valid();
        v["imports"] = json!({"../status":{"Status":{"A":"A"}}});
        assert!(parse_value(v.clone()).is_err());
        v["imports"] = json!({"./status":{"Status":{"A":{"nested":true}}}});
        assert!(parse_value(v).is_err());
    }

    #[test]
    fn regexes_are_masked_without_masking_division_or_jsx() {
        for code in [
            r#"function f(s){return /<br\s*\/>/.test(s)}"#,
            r#"const q=/"/;function f(s){return q.test(s)}"#,
            r#"const f=s=>/[/'<>]/.test(s)"#,
        ] {
            assert!(!looks_like_ui(code), "{code}");
        }
        assert!(looks_like_ui("function f(){return <b/>;}"));
        assert!(!looks_like_ui("function f(a,b){return a / b < 5 / 3;}"));
        let quotes = "'x';".repeat(100_000);
        assert!(!looks_like_ui(&quotes));
    }
    #[test]
    fn generator_seed_ignores_candidate_changes() {
        let a: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/full.json")).unwrap();
        let mut b = a.clone();
        b["candidates"] = serde_json::json!([]);
        b["thresholds"] = serde_json::json!({"min_relative_gain":0.5});
        let a = parse(&serde_json::to_vec(&a).unwrap()).unwrap();
        let b = parse(&serde_json::to_vec(&b).unwrap()).unwrap();
        assert_eq!(a.generation_seed, b.generation_seed);
        assert_ne!(a.hash, b.hash);
    }
    #[test]
    fn defaults_and_empty_candidates() {
        let parsed = parse_value(valid()).unwrap();
        assert!(parsed.manifest.candidates.is_empty());
        assert_eq!(parsed.manifest.thresholds.min_relative_gain, 0.10);
        assert_eq!(parsed.manifest.thresholds.min_absolute_gain_us, 1.0);
        assert_eq!(parsed.hash.len(), 64);
    }

    #[test]
    fn full_example_is_valid() {
        parse(include_bytes!("../tests/fixtures/full.json")).unwrap();
        let mut input: Value =
            serde_json::from_slice(include_bytes!("../tests/fixtures/full.json")).unwrap();
        input["candidates"][0]["source"] = json!("known-fix");
        parse_value(input).unwrap();
    }

    #[test]
    fn unknown_fields_rejected_at_every_object_level() {
        for path in ["", "/original", "/inputs", "/inputs/cases/0"] {
            let mut value = valid();
            value.pointer_mut(path).unwrap()["typo"] = json!(true);
            assert_eq!(
                parse_value(value).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
        for (key, value) in [
            ("runtime", json!({"typo":true})),
            ("thresholds", json!({"typo":true})),
            (
                "candidates",
                json!([{"id":"a","code":"f()","source":"agent","typo":true}]),
            ),
        ] {
            let mut input = valid();
            input[key] = value;
            assert_eq!(
                parse_value(input).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
    }

    #[test]
    fn invalid_values() {
        for (path, value) in [
            ("/version", json!(2)),
            ("/version", json!("1")),
            ("/original/entry", json!("a.b")),
            ("/original/entry", Value::Null),
            ("/original/code", json!(" \n")),
            ("/thresholds", json!({"min_relative_gain":1.1})),
            ("/thresholds", json!({"min_absolute_gain_us":-1})),
            ("/inputs/generated_sizes", json!([1, 1, 3])),
            ("/runtime", json!({"node":""})),
            ("/runtime", json!({"postgres":"17"})),
            (
                "/candidates",
                json!([{"id":"original","code":"f()","source":"agent"}]),
            ),
            (
                "/candidates",
                json!([{"id":"a","code":"f()","source":"other"}]),
            ),
        ] {
            let mut input = valid();
            // pointer_mut only visits existing keys, so insert optional root fields here.
            if path.matches('/').count() == 1 {
                input[&path[1..]] = value;
            } else if path == "/inputs/generated_sizes" {
                input["inputs"]["generated_sizes"] = value;
            } else {
                *input.pointer_mut(path).unwrap() = value;
            }
            assert_eq!(
                parse_value(input).err().unwrap().code,
                ExitCode::InvalidManifest,
                "{path}"
            );
        }
    }

    #[test]
    fn threshold_floors_cannot_be_lowered() {
        for thresholds in [
            json!({"min_relative_gain": 0}),
            json!({"min_relative_gain": 0.099999}),
            json!({"min_absolute_gain_us": 0}),
            json!({"min_absolute_gain_us": 0.999999}),
        ] {
            let mut input = valid();
            input["thresholds"] = thresholds;
            let error = parse_value(input).err().unwrap();
            assert_eq!(error.code, ExitCode::InvalidManifest);
            assert!(error.message.contains("[0.10, 1]"));
            assert!(error.message.contains(">= 1 microsecond"));
        }
        let mut input = valid();
        input["thresholds"] = json!({"min_relative_gain": 0.2, "min_absolute_gain_us": 2.0});
        parse_value(input).unwrap();
    }

    #[test]
    fn partial_threshold_defaults() {
        let mut input = valid();
        input["thresholds"] = json!({"min_relative_gain":0.2});
        assert_eq!(
            parse_value(input)
                .unwrap()
                .manifest
                .thresholds
                .min_absolute_gain_us,
            1.0
        );
    }

    #[test]
    fn sql_has_no_function_entry() {
        let mut input = valid();
        input["language"] = json!("sql");
        assert!(parse_value(input.clone()).is_err());
        input["original"] = json!({"code":"SELECT $1"});
        input["postgres"] = json!({"template":"snail_tpl_unit","parameters":[{"type":"int"}],"scales":[{"size":1,"args":[1],"jitter":[1]},{"size":10,"args":[10],"jitter":[1]},{"size":100,"args":[100],"jitter":[1]}]});
        parse_value(input).unwrap();
    }

    #[test]
    fn canonical_hash_ignores_whitespace_and_object_order() {
        let first = parse_value(valid()).unwrap();
        let input = br#"{ "inputs": {"cases": [{"args":[1]}]}, "candidates": [], "original": {"entry":"f", "code":"function f(x) { return x; }"}, "language":"js", "version":1 }"#;
        assert_eq!(first.hash, parse(input).unwrap().hash);
        let mut changed = valid();
        changed["original"]["code"] = json!("function f(x) {return x;}");
        assert_ne!(first.hash, parse_value(changed).unwrap().hash);
    }

    #[test]
    fn canonical_hash_is_invariant_to_nested_key_order() {
        // Keep these as raw input strings: constructing Value first would sort
        // keys before parse(), masking a future preserve_order feature change.
        let first = br#"{"version":1,"language":"js","original":{"code":"function f(x) { return x; }","entry":"f"},"candidates":[{"id":"a","code":"function f(x) { return x; }","source":"agent"}],"inputs":{"cases":[{"name":"object","args":[{"z":1,"a":{"y":2,"b":3}}]}]}}"#;
        let reordered = br#"{"inputs":{"cases":[{"args":[{"a":{"b":3,"y":2},"z":1}],"name":"object"}]},"candidates":[{"source":"agent","code":"function f(x) { return x; }","id":"a"}],"original":{"entry":"f","code":"function f(x) { return x; }"},"language":"js","version":1}"#;
        assert_eq!(parse(first).unwrap().hash, parse(reordered).unwrap().hash);
    }

    #[test]
    fn number_domains_default_and_reject_unknown_or_misplaced_values() {
        let mut v = valid();
        for domain in [None, Some("any"), Some("finite"), Some("integer")] {
            let mut number = json!({"type":"number"});
            if let Some(d) = domain {
                number["domain"] = json!(d);
            }
            v["inputs"]["types"] = json!([number]);
            let parsed = parse_value(v.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(&parsed.manifest.inputs.types).unwrap()[0]["domain"],
                domain.unwrap_or("any")
            );
        }
        for bad in [
            json!({"type":"number","domain":"positive"}),
            json!({"type":"number","domain":null}),
            json!({"type":"string","domain":"integer"}),
        ] {
            v["inputs"]["types"] = json!([bad]);
            assert_eq!(
                parse_value(v.clone()).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
    }

    #[test]
    fn collection_markers_and_wrappers_are_strict_and_bounded() {
        let mut v = valid();
        for good in [
            json!([{"type":"nullable","of":{"type":"array","scale":true,"items":{"type":"number"}}}]),
            json!([{"type":"object","fields":{"note":{"type":"optional","of":{"type":"string","scale":false}}}}]),
        ] {
            v["inputs"]["types"] = good;
            parse_value(v.clone()).unwrap();
        }
        for bad in [
            json!([{"type":"nullable"}]),
            json!([{"type":"nullable","of":{"type":"number"},"extra":1}]),
            json!([{"type":"optional","of":{"type":"number"}}]),
            json!([{"type":"nullable","of":{"type":"optional","of":{"type":"number"}}}]),
            json!([{"type":"number","scale":true}]),
            json!([{"type":"string","scale":null}]),
            json!([{"type":"string","scale":"true"}]),
            json!([{"type":"array","items":{"type":"string","scale":true}}]),
            json!([{"type":"string","scale":true},{"type":"array","scale":true,"items":{"type":"number"}}]),
        ] {
            v["inputs"]["types"] = bad;
            assert_eq!(
                parse_value(v.clone()).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
        let mut deep = json!({"type":"number"});
        for _ in 0..6 {
            deep = json!({"type":"nullable","of":deep});
        }
        v["inputs"]["types"] = json!([deep]);
        assert!(parse_value(v).is_err());
    }

    #[test]
    fn new_generator_and_mock_schema_is_strict_and_bounded() {
        let mut v = valid();
        v["inputs"]["types"] =
            json!([{"type":"object","fields":{"items":{"type":"array","items":{"type":"date"}}}}]);
        v["mocks"] = json!([{"name":"save","returns":null}]);
        parse_value(v.clone()).unwrap();
        for bad in [
            json!([{"type":"array","items":{"type":"number","typo":true}}]),
            json!([{"type":"unknown"}]),
        ] {
            v["inputs"]["types"] = bad;
            assert_eq!(
                parse_value(v.clone()).err().unwrap().code,
                ExitCode::InvalidManifest
            );
        }
        v["inputs"]["types"] = json!([]);
        v["mocks"] = json!([{"name":"save"},{"name":"save"}]);
        assert!(parse_value(v.clone()).is_err());
        v["mocks"] = json!([]);
        v["inputs"]["generated_sizes"] = json!([1, 10, 1000001]);
        parse_value(v).unwrap(); // Old v1 size values still parse; runtime limits are exit 4.
    }

    #[test]
    fn ui_heuristic_rejects_clear_jsx_markers() {
        for code in [
            "return <div />",
            "return <Widget value={x} />",
            "return <div>x</div>",
            "return <>x</>",
            "return </Widget>",
            "import React from 'react'",
            "import { createElement } from \"react\"",
            "import 'react'",
            "const React = require('react')",
            "React.createElement('div')",
            "ReactDOM.render(x)",
        ] {
            assert!(looks_like_ui(code), "{code}");
        }
    }

    #[test]
    fn ui_heuristic_allows_normal_typescript() {
        for code in [
            "function f(x) { return \"<b>\" + x + \"</b>\"; }",
            "const s = `</Tag><Widget />`; // React.createElement()",
            "/* return <Widget /> */ function f(x) { return x; }",
            "import /* 'react' */ x from 'elsewhere'",
            "function f() { return `React.createElement('x')`; }",
            "// import 'react'\nfunction f(x) { return x; }",
            "function f<T extends object>(x: T) { return x; }",
            "function f(x: Array<string | number>) { return x; }",
            "function f(x: Map<string, number>) { return x; }",
            "function f(a: number[]) { for (let i = 0; i<a.length; i++) a.map(x => x); }",
            "const f = <T,>(x: T) => x",
            "function f(x) { return x < 3; }",
            "const f = <T>(x: T): T => x",
            "const word = 'react'; function createRoot(x) { return x; }",
        ] {
            assert!(!looks_like_ui(code), "{code}");
        }
    }
}

#[cfg(test)]
mod sqlite_raw_contracts {
    use super::*;
    use serde_json::{Value, json};

    fn valid() -> Value {
        json!({
            "version": 1, "language": "sqlite",
            "sqlite": {"template": "fixture.db", "parameters": [{"type":"integer"},{"type":"real"},{"type":"blob"}]},
            "original": {"code":"SELECT ?, ?, ?"},
            "candidates": [{"id":"candidate", "code":"SELECT ?, ?, ?", "source":"agent"}],
            "inputs": {"cases":[{"args":[i64::MIN, -0.0, [0,255]]}], "seed":17},
            "workload":[{"name":"real","cases":[{"args":[i64::MAX, 1.0, []]}]}]
        })
    }
    fn parse_value(value: &Value) -> Error {
        match parse(&serde_json::to_vec(value).unwrap()) {
            Ok(_) => panic!("invalid SQLite manifest parsed"),
            Err(e) => e,
        }
    }

    #[test]
    fn valid_sqlite_parses_with_its_own_options_and_source_ranges() {
        let mut value = valid();
        let parsed = parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let sqlite = parsed.manifest.sqlite.as_ref().unwrap();
        assert!(sqlite.template.is_absolute() && sqlite.template.ends_with("fixture.db"));
        assert_eq!(parsed.manifest.language, "sqlite");
        assert!(parsed.manifest.postgres.is_none() && parsed.manifest.python.is_none());
        value["original"] =
            json!({"code_file":{"path":"does-not-exist.sql","start_line":1,"end_line":1}});
        assert_eq!(parse_value(&value).code, ExitCode::InvalidManifest);
        value["original"]["code_file"]["start_line"] = json!(0);
        assert_eq!(parse_value(&value).code, ExitCode::InvalidManifest);
        let mut stray = valid();
        stray["language"] = json!("js");
        stray["original"]["entry"] = json!("f");
        assert_eq!(parse_value(&stray).code, ExitCode::InvalidManifest);
    }
    #[test]
    fn sqlite_seed_identity_includes_parameter_options_without_hiding_explicit_seed() {
        let a = valid();
        let mut b = a.clone();
        b["sqlite"]["template"] = json!("another.db");
        assert_ne!(
            shared_generation_seed(&a, "sqlite", None).unwrap(),
            shared_generation_seed(&b, "sqlite", None).unwrap()
        );
        assert_eq!(shared_generation_seed(&a, "sqlite", Some(17)).unwrap(), 17);
        assert_eq!(shared_generation_seed(&b, "sqlite", Some(17)).unwrap(), 17);
        b = a.clone();
        b["sqlite"]["parameters"][0] = json!({"type":"text"});
        assert_ne!(
            shared_generation_seed(&a, "sqlite", None).unwrap(),
            shared_generation_seed(&b, "sqlite", None).unwrap()
        );
    }
    #[test]
    fn typed_cases_and_independent_workloads_fail_closed() {
        let value = valid();
        assert!(validate_sqlite_raw(&value).is_ok());
        let mut bad = value.clone();
        bad["inputs"]["cases"][0]["args"][0] = json!(u64::MAX);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["inputs"]["cases"][0]["args"][1] = json!(1);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["inputs"]["cases"][0]["args"][2] = json!([256]);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["workload"][0]["cases"][0]["args"][2] = json!([-1]);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["inputs"]["types"] = json!([]);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["inputs"]["generated_sizes"] = json!([1, 2, 3]);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["postgres"] = json!({});
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["sqlite"]["unknown"] = json!(true);
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        bad = value.clone();
        bad["thresholds"] = json!({"min_relative_gain":0.01});
        assert_eq!(parse_value(&bad).code, ExitCode::InvalidManifest);
        let raw = br#"{"version":1,"language":"sqlite","sqlite":{"template":"fixture.db","parameters":[{"type":"real"}]},"original":{"code":"SELECT ?"},"candidates":[],"inputs":{"cases":[{"args":[1e400]}]}}"#;
        let error = match parse(raw) {
            Ok(_) => panic!("non-finite SQLite real admitted"),
            Err(e) => e,
        };
        assert_eq!(error.code, ExitCode::InvalidManifest);
    }
}
