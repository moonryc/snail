//! Exact package capabilities: resolve metadata without executing installed code.
use crate::error::{Error, ExitCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Provenance {
    pub packages: Vec<Package>,
    pub lockfile: Option<PathBuf>,
    pub lockfile_hash: Option<String>,
    #[serde(default)]
    pub module_graph_hash: Option<String>,
    pub read_allowlist: Vec<PathBuf>,
    #[serde(default)]
    pub excluded_read_dirs: Vec<PathBuf>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub root: PathBuf,
    pub dependency: bool,
    pub lockfile_hash: Option<String>,
}
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Resolution {
    pub provenance: Provenance,
    #[serde(default)]
    pub module_context: Option<crate::relative_imports::Context>,
    #[serde(default)]
    pub entries: Value,
    #[serde(default)]
    pub modules: Value,
}

fn refused(reason: impl Into<String>) -> Error {
    Error::new(ExitCode::Unsupported, reason)
}

pub fn validate_names(names: &[String], language: &str) -> Result<(), Error> {
    if names.len() > 32 || (language == "sql" && !names.is_empty()) {
        return Err(Error::invalid(
            "packages supports at most 32 exact TS/JS package specifiers",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for name in names {
        let parts: Vec<_> = name.split('/').collect();
        let scoped = name.starts_with('@');
        if name.is_empty()
            || (scoped && parts.len() < 2)
            || !seen.insert(name)
            || parts.iter().enumerate().any(|(i, part)| {
                let part = if scoped && i == 0 { &part[1..] } else { part };
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            return Err(Error::invalid(format!(
                "invalid or duplicate exact package name: {name}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Token<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

// Reuse the whole-file lexer, not a comment/string regex. Ambiguous lexical
// contexts fail closed. Module syntax is deliberately a small documented subset.
fn tokens(code: &str) -> Result<Vec<Token<'_>>, Error> {
    let mut spans = crate::source_lex::js_spans(code)
        .ok_or_else(|| refused("package admission: ambiguous JavaScript lexical context"))?;
    spans.sort_by_key(|s| s.start);
    let mut result = Vec::new();
    let mut i = 0;
    while i < code.len() {
        if let Some(span) = spans.iter().find(|s| s.start == i) {
            let end = spans
                .iter()
                .filter(|s| s.start == i)
                .map(|s| s.end)
                .max()
                .unwrap_or(span.end);
            let text = &code[i..end];
            if text.starts_with(['\'', '"']) {
                result.push(Token {
                    text,
                    start: i,
                    end,
                });
            } else if text.starts_with('`')
                && text.contains("${")
                && (text.contains("require") || text.contains("import"))
            {
                return Err(refused(
                    "package admission: module operations in template substitutions are unsupported",
                ));
            }
            i = end;
        } else {
            let start = i;
            let b = code.as_bytes()[i];
            if b == b'\\' {
                return Err(refused(
                    "package admission: escaped identifiers are unsupported",
                ));
            }
            i += 1;
            if b.is_ascii_alphabetic() || b"_$".contains(&b) || b >= 128 {
                while i < code.len()
                    && (code.as_bytes()[i].is_ascii_alphanumeric()
                        || b"_$".contains(&code.as_bytes()[i])
                        || code.as_bytes()[i] >= 128)
                {
                    i += 1;
                }
            }
            if !b.is_ascii_whitespace() {
                result.push(Token {
                    text: &code[start..i],
                    start,
                    end: i,
                });
            }
        }
    }
    Ok(result)
}
fn specifier<'a>(token: &'a Token<'_>, allowed: &[String]) -> Result<&'a str, Error> {
    let t = token.text;
    if t.len() < 2 || !t.starts_with(['\'', '"']) || t.contains('\\') {
        return Err(refused(
            "package admission: require/import needs an exact literal package name",
        ));
    }
    let name = &t[1..t.len() - 1];
    if !allowed.iter().any(|a| a == name) {
        return Err(refused(format!("package not allowlisted: {name}")));
    }
    Ok(name)
}

/// Validate every module operation before starting any submitted code. Lower
/// static default/named/namespace/side-effect imports to the realm-local loader.
pub fn prepare_code(code: &str, allowed: &[String]) -> Result<String, Error> {
    prepare(code, allowed, None)
}
pub fn prepare_module_code(
    code: &str,
    allowed: &[String],
    targets: &std::collections::BTreeMap<String, crate::relative_imports::Target>,
) -> Result<String, Error> {
    prepare(code, allowed, Some(targets))
}
fn runtime_name<'a>(
    name: &'a str,
    targets: Option<&'a std::collections::BTreeMap<String, crate::relative_imports::Target>>,
) -> (bool, &'a str) {
    match targets.and_then(|m| m.get(name)) {
        Some(crate::relative_imports::Target::Relative { .. }) => (true, name),
        Some(crate::relative_imports::Target::Package { entry }) => (false, entry),
        _ => (false, name),
    }
}
fn prepare(
    code: &str,
    allowed: &[String],
    targets: Option<&std::collections::BTreeMap<String, crate::relative_imports::Target>>,
) -> Result<String, Error> {
    if !["require", "import", "export", "\\"]
        .iter()
        .any(|word| code.contains(word))
    {
        return Ok(code.to_owned());
    }
    let ts = tokens(code)?;
    let mut edits = Vec::new();
    let mut i = 0;
    while i < ts.len() {
        let t = &ts[i];
        let previous = i.checked_sub(1).map(|j| ts[j].text);
        let next = ts.get(i + 1).map(|t| t.text);
        let member = previous == Some(".");
        let property = next == Some(":")
            || (matches!(previous, Some("{" | ",")) && next == Some("(") && {
                let mut depth = 0;
                let mut method = false;
                for j in i + 1..ts.len() {
                    if ts[j].text == "(" {
                        depth += 1;
                    }
                    if ts[j].text == ")" {
                        depth -= 1;
                        if depth == 0 {
                            method = ts.get(j + 1).is_some_and(|t| t.text == "{");
                            break;
                        }
                    }
                }
                method
            });
        let statement_start = i == 0
            || matches!(previous, Some(";" | "{" | "}"))
            || i > 0 && code[ts[i - 1].end..t.start].contains(['\n', '\r']);
        if !member && !property && t.text == "import" && next == Some(".") {
            return Err(refused("import.meta is unsupported in measured code"));
        }
        if member || property {
            i += 1;
            continue;
        }
        if t.text == "require" && next == Some("(") {
            if ts.get(i + 1).map(|t| t.text) != Some("(")
                || ts.get(i + 3).map(|t| t.text) != Some(")")
            {
                return Err(refused(
                    "package admission: only require('exact-package') calls are supported",
                ));
            }
            specifier(&ts[i + 2], allowed)?;
            i += 4;
        } else if t.text == "import" && (statement_start || next == Some("(")) {
            let first = ts.get(i + 1).ok_or_else(|| refused("incomplete import"))?;
            let keep;
            let (end, replacement) = if first.text.starts_with(['\'', '"']) {
                let name = specifier(first, allowed)?;
                let (preserve, resolved) = runtime_name(name, targets);
                keep = preserve;
                let name = resolved;
                (
                    i + 1,
                    format!("require({});", serde_json::to_string(name).unwrap()),
                )
            } else {
                let from = (i + 1..ts.len())
                    .find(|&j| ts[j].text == "from" || matches!(ts[j].text, ";" | "(" | "="))
                    .filter(|&j| ts[j].text == "from")
                    .ok_or_else(|| {
                        refused("package admission: only static imports are supported")
                    })?;
                let literal = ts
                    .get(from + 1)
                    .ok_or_else(|| refused("incomplete import"))?;
                let name = specifier(literal, allowed)?;
                let (preserve, resolved) = runtime_name(name, targets);
                keep = preserve;
                let name = resolved;
                let binding = &ts[i + 1..from];
                let binding =
                    if binding.len() == 1 && crate::manifest::is_identifier(binding[0].text) {
                        binding[0].text.to_owned()
                    } else if binding.len() == 3
                        && binding[0].text == "*"
                        && binding[1].text == "as"
                        && crate::manifest::is_identifier(binding[2].text)
                    {
                        binding[2].text.to_owned()
                    } else if binding.first().map(|t| t.text) == Some("{")
                        && binding.last().map(|t| t.text) == Some("}")
                    {
                        let mut out = String::from("{");
                        for b in &binding[1..binding.len() - 1] {
                            if b.text == "as" {
                                out.push(':');
                            } else if b.text == "," || crate::manifest::is_identifier(b.text) {
                                out.push_str(b.text);
                                out.push(' ');
                            } else {
                                return Err(refused("unsupported named import binding"));
                            }
                        }
                        out.push('}');
                        out
                    } else {
                        return Err(refused("package admission: unsupported import binding"));
                    };
                (
                    from + 1,
                    format!(
                        "const {binding}=require({});",
                        serde_json::to_string(name).unwrap()
                    ),
                )
            };
            let end = if ts.get(end + 1).map(|t| t.text) == Some(";") {
                end + 1
            } else {
                end
            };
            if !keep {
                edits.push((t.start, ts[end].end, replacement));
            }
            i = end + 1;
        } else if t.text == "export" && statement_start && targets.is_none() {
            return Err(refused(
                "package admission: exports are unsupported in function snippets",
            ));
        } else {
            i += 1;
        }
    }
    let mut output = code.to_owned();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    Ok(output)
}

pub(crate) const RESOLVER: &str = include_str!("package_resolver.cjs");

impl Resolution {
    pub(crate) fn hash_graph(&mut self) {
        use sha2::{Digest, Sha256};
        self.provenance.module_graph_hash = Some(format!(
            "{:x}",
            Sha256::digest(
                crate::json_input::canonical(
                    &serde_json::json!({"packages":self.modules,"context":self.module_context}),
                    false
                )
                .expect("serializable graph")
            )
        ));
    }
}

/// Resolve presence without requiring or importing installed source.
pub fn presence(repo: &std::path::Path, names: &[String]) -> Result<Vec<String>, Error> {
    if names.len() > 256 {
        return Err(refused("package presence limit exceeded (256 names)"));
    }
    for name in names {
        validate_names(std::slice::from_ref(name), "ts")?;
    }
    let repo = std::fs::canonicalize(repo)
        .map_err(|_| Error::invalid("cannot resolve package lookup directory"))?;
    if !repo.is_dir() {
        return Err(Error::invalid(
            "package lookup directory must be a directory",
        ));
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    crate::execution::package_presence(&repo, names)
}

pub fn declared(repo: &std::path::Path) -> Result<Vec<String>, Error> {
    let path = repo.join("package.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    if std::fs::metadata(&path)
        .map_err(|_| refused("cannot read package.json"))?
        .len()
        > 1024 * 1024
    {
        return Err(refused("package.json exceeds 1 MiB"));
    }
    let value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(path).map_err(|_| refused("cannot read package.json"))?,
    )
    .map_err(|_| refused("cannot parse package.json"))?;
    let names: std::collections::BTreeSet<_> = ["dependencies", "devDependencies"]
        .iter()
        .filter_map(|key| value[*key].as_object())
        .flat_map(|o| o.keys().cloned())
        .collect();
    Ok(names.into_iter().collect())
}
