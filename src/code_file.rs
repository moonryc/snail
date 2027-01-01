//! Read-only, bounded manifest source ranges. Paths never enter report metadata.
use crate::{error::Error, source_lex::close_delimiter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

mod binding_range;
mod fragment;
mod js_boundary;
pub(crate) use fragment::Fragment;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub path: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
}
#[derive(Clone, Serialize)]
pub struct Record {
    #[serde(skip)]
    pub(crate) path: PathBuf,
    #[serde(skip)]
    pub(crate) fragment: Option<Fragment>,
    pub variant: String,
    pub file_hash: String,
    pub start_line: usize,
    pub end_line: usize,
}

pub(crate) struct Snapshot {
    pub text: String,
    pub hash: String,
    selected: std::ops::Range<usize>,
}

impl Snapshot {
    pub fn code(&self) -> &str {
        &self.text[self.selected.clone()]
    }

    pub fn prefix(&self) -> &str {
        &self.text[..self.selected.start]
    }

    pub fn suffix(&self) -> &str {
        &self.text[self.selected.end..]
    }

    pub fn verify_js_splice(
        &self,
        path: &Path,
        language: &str,
        replacement: &str,
        first_suffix_line: usize,
    ) -> Result<(), Error> {
        js_boundary::verify(
            path,
            language,
            &self.text,
            self.selected.clone(),
            replacement,
            first_suffix_line,
        )
    }
}

pub fn read(range: &Range, base: &Path, language: &str) -> Result<(String, String), Error> {
    let snapshot = read_snapshot(range, base, language)?;
    Ok((snapshot.code().to_owned(), snapshot.hash))
}

pub(crate) fn read_snapshot(range: &Range, base: &Path, language: &str) -> Result<Snapshot, Error> {
    let snapshot = read_details(range, base, language)?;
    if language == "sqlite" {
        one_sqlite_statement(snapshot.code())?;
    }
    Ok(snapshot)
}
/// A SQLite range is exactly one statement in the SQLite dialect: never a
/// JS declaration or a PostgreSQL-only form. Worker admission is still stricter.
fn one_sqlite_statement(code: &str) -> Result<(), Error> {
    let parsed = std::panic::catch_unwind(|| {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SQLiteDialect {}, code)
    });
    match parsed {
        Ok(Ok(statements)) if statements.len() == 1 => Ok(()),
        _ => Err(Error::invalid(
            "SQLite code_file range must parse as one SQL statement",
        )),
    }
}
pub(crate) fn python_scaffold(
    range: &Range,
    base: &Path,
    metadata: &crate::python::Metadata,
) -> Result<(crate::python::Declaration, Vec<Value>), Error> {
    let snapshot = read_details(range, base, "python")?;
    metadata.scaffold(
        snapshot.code(),
        Some((&snapshot.text, range.start_line, range.end_line)),
    )
}

pub(crate) fn selection(
    range: &Range,
    base: &Path,
    language: &str,
    entry: Option<&str>,
) -> Result<(Fragment, Snapshot), Error> {
    let snapshot = read_details(range, base, language)?;
    Ok((
        Fragment::parse(snapshot.code(), snapshot.prefix(), entry)?,
        snapshot,
    ))
}
fn read_details(range: &Range, base: &Path, language: &str) -> Result<Snapshot, Error> {
    if range.start_line == 0 || range.end_line < range.start_line {
        return Err(Error::invalid(
            "code_file requires 1-based inclusive start_line <= end_line",
        ));
    }
    let path = base.join(&range.path);
    if !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err(Error::invalid("code_file must be a regular UTF-8 file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        options.custom_flags(0x4); // O_NONBLOCK: never hang on a substituted FIFO.
        #[cfg(target_os = "linux")]
        options.custom_flags(0x800);
    }
    let file = options
        .open(&path)
        .map_err(|_| Error::invalid("cannot read code_file"))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::invalid("code_file must be a regular UTF-8 file"));
    }
    let mut bytes = Vec::new();
    file.take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::invalid("cannot read code_file"))?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(Error::invalid("code_file exceeds 8 MiB"));
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::invalid("code_file must be UTF-8"))?;
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    if range.end_line > lines.len() {
        return Err(Error::invalid("code_file line range exceeds file"));
    }
    let start = lines[..range.start_line - 1].iter().map(|l| l.len()).sum();
    let end = lines[..range.end_line].iter().map(|l| l.len()).sum();
    let jsx = if language != "sql" && language != "python" {
        let jsx_possible = path
            .extension()
            .is_some_and(|e| ["tsx", "jsx", "js", "mjs", "cjs"].iter().any(|v| e == *v));
        crate::source_lex::source_context(&text, jsx_possible)
            .map_err(|failure| failure.range_error(&text))?
    } else {
        None
    };
    if let Some(offset) = jsx.filter(|&offset| offset < end) {
        return Err(Error::invalid(format!(
            "unsupported source context: JSX before the range at line {}",
            crate::source_lex::line_at(&text, offset)
        )));
    }
    // JSX after the range cannot alter prior boundaries; do not feed its text
    // (including apostrophes) back into the ordinary JS lexer.
    let lexical = if jsx.is_some() { &text[..end] } else { &text };
    if language != "python" {
        crate::source_lex::boundaries(lexical, language, start, end)?;
    }
    if language != "sql"
        && path.extension().is_some_and(|e| e == "tsx" || e == "jsx")
        && !crate::source_lex::top_level_prefix(&text[..start])
        && !fragment::class_member_prefix(&text[..start])
    {
        return Err(Error::invalid(format!(
            "code_file range must start at top level in .tsx/.jsx (line {})",
            range.start_line
        )));
    }
    if end - start > 256 * 1024 {
        return Err(Error::invalid("code_file range exceeds 256 KiB"));
    }
    if matches!(language, "js" | "ts") {
        let jsx_syntax =
            jsx.is_some() || path.extension().is_some_and(|e| e == "tsx" || e == "jsx");
        binding_range::validate(&text, start..end, language == "ts", jsx_syntax)?;
    }
    Ok(Snapshot {
        hash: format!("{:x}", Sha256::digest(text.as_bytes())),
        text,
        selected: start..end,
    })
}

pub fn resolve(value: &mut Value, base: &Path) -> Result<Vec<Record>, Error> {
    let language = value["language"].as_str().unwrap_or("").to_owned();
    let mut records = Vec::new();
    let entry = value["original"]["entry"].as_str().map(str::to_owned);
    let python = if language == "python"
        && (value["original"].get("code_file").is_some()
            || value["candidates"].as_array().is_some_and(|candidates| {
                candidates
                    .iter()
                    .any(|candidate| candidate.get("code_file").is_some())
            })) {
        let options: crate::python::Options = serde_json::from_value(value["python"].clone())
            .map_err(|_| Error::invalid("Python requires an explicit interpreter"))?;
        Some(crate::python::Metadata::discover(
            &options.interpreter,
            base,
        )?)
    } else {
        None
    };
    if let Some(original) = value.get_mut("original") {
        resolve_variant(
            original,
            "original".into(),
            &language,
            base,
            entry.as_deref(),
            python.as_ref(),
            &mut records,
        )?;
    }
    if let Some(candidates) = value["candidates"].as_array_mut() {
        for candidate in candidates {
            let id = candidate["id"].as_str().unwrap_or("").to_owned();
            resolve_variant(
                candidate,
                id,
                &language,
                base,
                entry.as_deref(),
                python.as_ref(),
                &mut records,
            )?;
        }
    }
    if let Some(fragment) = records
        .iter()
        .find(|r| r.variant == "original")
        .and_then(|r| r.fragment.as_ref())
        && let Some(candidates) = value["candidates"].as_array()
    {
        for candidate in candidates {
            if let Some(code) = candidate["code"].as_str() {
                fragment.validate_method_candidate(code)?;
            }
        }
    }
    Ok(records)
}
fn resolve_variant(
    value: &mut Value,
    variant: String,
    language: &str,
    base: &Path,
    entry: Option<&str>,
    python: Option<&crate::python::Metadata>,
    records: &mut Vec<Record>,
) -> Result<(), Error> {
    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };
    let Some(range) = object.remove("code_file") else {
        return Ok(());
    };
    if object.contains_key("code") {
        return Err(Error::invalid("supply exactly one of code or code_file"));
    }
    let range: Range =
        serde_json::from_value(range).map_err(|_| Error::invalid("invalid code_file object"))?;
    let snapshot = read_details(&range, base, language)?;
    let code = snapshot.code();
    let fragment = if let Some(metadata) = python {
        Some(Fragment::python(
            code,
            &snapshot.text,
            range.start_line,
            range.end_line,
            entry,
            metadata,
        )?)
    } else if language == "sqlite" {
        one_sqlite_statement(code)?;
        None
    } else if language == "sql" {
        let statements = crate::sql::parse_query_sql(code)
            .map_err(|_| Error::invalid("code_file range must parse as one SQL statement"))?;
        if statements.len() != 1 {
            return Err(Error::invalid(
                "code_file range must parse as one SQL statement",
            ));
        }
        None
    } else {
        Some(Fragment::parse(code, snapshot.prefix(), entry)?)
    };
    object.insert(
        "code".into(),
        json!(fragment.as_ref().map_or(code, |f| &f.code)),
    );
    records.push(Record {
        path: std::fs::canonicalize(base.join(&range.path))
            .map_err(|_| Error::invalid("cannot resolve code_file"))?,
        variant,
        fragment,
        file_hash: snapshot.hash,
        start_line: range.start_line,
        end_line: range.end_line,
    });
    Ok(())
}

/// Conservative lexical gate; V8 syntax compilation runs separately before evaluation.
/// Reject ambiguous ranges rather than accidentally including neighboring statements.
pub(crate) fn function_shape(code: &str) -> bool {
    let Some(masked) = crate::source_lex::mask_js(code) else {
        return false;
    };
    let trimmed = masked.trim();
    let text = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
    let declaration = text
        .strip_prefix("async ")
        .unwrap_or(text)
        .starts_with("function ");
    if declaration {
        let Some(start) = function_body_start(text) else {
            return false;
        };
        let names: Vec<_> = text[..start]
            .split("function ")
            .skip(1)
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || "_$".contains(*c))
                    .collect::<String>()
            })
            .collect();
        if names.is_empty() || names[0].is_empty() || names.iter().any(|n| n != &names[0]) {
            return false;
        }
        return balanced_body(&text[start..]);
    }
    let Some(rest) = binding_rest(text) else {
        return false;
    };
    let Some((binding, expr)) = rest.split_once('=') else {
        return false;
    };
    let name = binding.split(':').next().unwrap_or("").trim();
    if !crate::manifest::is_identifier(name) {
        return false;
    }
    let expr = expr.trim();
    let expr = expr.strip_prefix("async ").unwrap_or(expr);
    if expr.starts_with("function") {
        return function_body_start(expr).is_some_and(|i| balanced_body(&expr[i..]));
    }
    // An arrow inside a default argument is not the declaration's arrow.
    let arrow = if expr.starts_with('(') {
        let Some(end) = delimited_end(expr) else {
            return false;
        };
        expr[end..].find("=>").map(|index| end + index)
    } else {
        expr.find("=>")
    };
    let Some(arrow) = arrow else {
        return false;
    };
    let (args, body) = (&expr[..arrow], &expr[arrow + 2..]);
    if !(args.trim().starts_with('(')
        || crate::manifest::is_identifier(args.trim().split(':').next().unwrap_or("")))
    {
        return false;
    }
    if body.trim_start().starts_with('{') {
        return balanced_body(body.trim());
    }
    // Concise arrow body must have no top-level comma, semicolon or extra declaration.
    let mut depth = Vec::new();
    for b in body.bytes() {
        match b {
            b'(' | b'[' | b'{' => depth.push(b),
            b')' | b']' | b'}' => {
                if depth.pop().map(close_delimiter) != Some(b) {
                    return false;
                }
            }
            b',' | b';' if depth.is_empty() => return false,
            _ => (),
        }
    }
    !body.trim().is_empty() && depth.is_empty()
}
fn binding_rest(text: &str) -> Option<&str> {
    ["const ", "let ", "var "]
        .into_iter()
        .find_map(|p| text.strip_prefix(p))
}

fn function_body_start(text: &str) -> Option<usize> {
    let paren = text.find(['(', '{'])?;
    if text.as_bytes()[paren] != b'(' {
        return None;
    }
    let after_params = paren + delimited_end(&text[paren..])?;
    // Return type literals/generics are still conservatively refused when ambiguous.
    text[after_params..]
        .find('{')
        .map(|brace| after_params + brace)
}

// The input has its literals and comments masked. Find the matching close of
// its first delimiter, not e.g. a function call inside a destructured default.
fn delimited_end(text: &str) -> Option<usize> {
    if !text.starts_with(['(', '{', '[']) {
        return None;
    }
    let mut stack = Vec::new();
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' | b'{' | b'[' => stack.push(b),
            b')' | b'}' | b']' => {
                if stack.pop().map(close_delimiter) != Some(b) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(i + 1);
                }
            }
            _ => (),
        }
    }
    None
}

fn balanced_body(text: &str) -> bool {
    delimited_end(text).is_some_and(|end| text[end..].trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_neighboring_statements_and_partial_functions() {
        for code in [
            "function f(x){return x}\nfunction g(){}",
            "const f=x=>x; const g=x=>x",
            "function f(){",
            "const f=()=>1, g=()=>2",
            "import x from 'x'",
        ] {
            assert!(!function_shape(code), "{code}");
        }
        for code in [
            "function f(x: number){return x;}",
            "const f = (x: number) => x * 2;",
            "const f = x => ({x});",
            "async function f(){return /[{}]/.test('{}');}",
        ] {
            assert!(function_shape(code), "{code}");
        }
    }
    #[cfg(target_os = "macos")]
    fn python_range(
        root: &Path,
        source: &str,
        start: usize,
        end: usize,
    ) -> Result<(Value, Vec<Record>), Error> {
        fs::write(root.join("rows.py"), source).unwrap();
        let interpreter = PathBuf::from(
            std::env::var_os("SNAIL_TEST_PYTHON").unwrap_or_else(|| "python3.12".into()),
        );
        let mut value = json!({"language":"python","python":{"interpreter":interpreter},"original":{"entry":"f","code_file":{"path":"rows.py","start_line":start,"end_line":end}},"candidates":[]});
        let records = resolve(&mut value, root)?;
        Ok((value, records))
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn python_range_never_executes_surrounding_module() {
        let root = tempfile::tempdir().unwrap();
        let source = "raise RuntimeError('not executed')\n\ndef f(xs):\n    return sorted(xs)\n";
        let (value, records) = python_range(root.path(), source, 3, 4).unwrap();
        assert_eq!(
            value["original"]["code"],
            "def f(xs):\n    return sorted(xs)\n"
        );
        assert_eq!(
            records[0].file_hash,
            format!("{:x}", Sha256::digest(source.as_bytes()))
        );
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn python_range_method_round_trip_preserves_string_tokens() {
        let root = tempfile::tempdir().unwrap();
        for (decorator, receiver) in [
            ("", "self, "),
            ("    @classmethod\n", "cls, "),
            ("    @staticmethod\n", ""),
        ] {
            let selected = format!(
                "{decorator}    def f({receiver}xs):\n        text = \"\"\"start\u{2028}continuation\n  literal\n      end\"\"\"\n        return (text, sorted(xs))\n"
            );
            let source = format!("class Rows:\n{selected}");
            let (value, records) =
                python_range(root.path(), &source, 2, source.lines().count()).unwrap();
            let measured = value["original"]["code"].as_str().unwrap();
            assert_eq!(
                measured
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .collect::<String>(),
                "deff(xs):"
            );
            let restored = records[0]
                .fragment
                .as_ref()
                .unwrap()
                .replacement(measured)
                .unwrap();
            assert_eq!(restored, selected);
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn python_range_refuses_partial_and_stateful_context() {
        let root = tempfile::tempdir().unwrap();
        for (source, start, end, code) in [
            (
                "def f(xs):\n    return xs\ndef g(xs):\n    return xs\n",
                1,
                4,
                crate::error::ExitCode::InvalidManifest,
            ),
            (
                "class Rows:\n    @staticmethod\n    def f(xs):\n        return xs\n",
                2,
                2,
                crate::error::ExitCode::InvalidManifest,
            ),
            (
                "class Rows:\n    def f(self,xs):\n        return [self for x in xs]\n",
                2,
                3,
                crate::error::ExitCode::Unsupported,
            ),
            (
                "VALUE = 1\ndef f(xs):\n    return VALUE\n",
                2,
                3,
                crate::error::ExitCode::Unsupported,
            ),
        ] {
            let error = match python_range(root.path(), source, start, end) {
                Ok(_) => panic!("range was admitted"),
                Err(error) => error,
            };
            assert_eq!(error.code, code, "{error}");
        }
    }
}
