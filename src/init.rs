//! Conservative manifest scaffolding, never candidate execution or evaluation.
use crate::error::{Error, ExitCode};
use clap::ValueEnum;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, ValueEnum)]
pub enum Language {
    Ts,
    Sql,
    Python,
}
impl Language {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ts => "ts",
            Self::Sql => "sql",
            Self::Python => "python",
        }
    }
}

pub fn skeleton(
    language: Language,
    file: Option<&Path>,
    lines: Option<&str>,
) -> Result<Value, Error> {
    skeleton_with_repo(language, file, lines, None)
}
pub fn skeleton_with_repo(
    language: Language,
    file: Option<&Path>,
    lines: Option<&str>,
    repo: Option<&Path>,
) -> Result<Value, Error> {
    skeleton_with_interpreter(language, file, lines, repo, None)
}
pub fn skeleton_with_interpreter(
    language: Language,
    file: Option<&Path>,
    lines: Option<&str>,
    repo: Option<&Path>,
    interpreter: Option<&Path>,
) -> Result<Value, Error> {
    let base =
        std::env::current_dir().map_err(|e| Error::internal("cannot resolve source base", e))?;
    let python = if matches!(language, Language::Python) {
        Some(crate::python::Metadata::discover(
            interpreter
                .ok_or_else(|| Error::new(ExitCode::Usage, "Python init requires --interpreter"))?,
            &base,
        )?)
    } else {
        if interpreter.is_some() {
            return Err(Error::new(
                ExitCode::Usage,
                "--interpreter requires --lang python",
            ));
        }
        None
    };
    let mut python_signature = None;
    if file.is_some() != lines.is_some() {
        return Err(Error::new(
            ExitCode::Usage,
            "--code-file and --lines must be supplied together",
        ));
    }
    let mut original = json!({"code": match language { Language::Ts => "function f(x: number): number { return x; }", Language::Sql => "SELECT 1 AS value;", Language::Python => "def f(x: 'int'):\n    return x\n" }});
    let mut source_file = None;
    let code = if let (Some(file), Some(lines)) = (file, lines) {
        let (start, end) = lines.split_once('-').ok_or_else(|| {
            Error::new(ExitCode::Usage, "--lines must be a-b (1-based inclusive)")
        })?;
        let number = |s: &str| {
            s.parse::<usize>()
                .map_err(|_| Error::new(ExitCode::Usage, "--lines must be a-b (1-based inclusive)"))
        };
        let range = crate::code_file::Range {
            path: file.to_owned(),
            start_line: number(start)?,
            end_line: number(end)?,
        };
        let base = std::env::current_dir()
            .map_err(|e| Error::internal("cannot resolve source base", e))?;
        let code = if let Some(metadata) = &python {
            let (declaration, types) = crate::code_file::python_scaffold(&range, &base, metadata)?;
            let code = declaration.code.clone();
            python_signature = Some((declaration, types));
            code
        } else {
            crate::code_file::read(&range, &base, language.name())?.0
        };
        // Absolute reference stays correct whether stdout is redirected or --out is used.
        let path: PathBuf = std::fs::canonicalize(base.join(file))
            .map_err(|_| Error::invalid("cannot resolve code_file"))?;
        source_file = Some(path.clone());
        original = json!({"code_file":{"path":path,"start_line":range.start_line,"end_line":range.end_line}});
        code
    } else {
        original["code"].as_str().unwrap().to_owned()
    };
    let mut manifest = json!({"version":1,"language":language.name(),"original":original,"candidates":[],"inputs":{"cases":[]}});
    match language {
        Language::Ts => {
            if let Some(file) = &source_file {
                let (_inferred, names) = crate::relative_imports::imported_packages(file, true)?;
                crate::packages::validate_names(&names, "ts")?;
                let missing = crate::packages::presence(file.parent().unwrap(), &names)?;
                if let Some(message) = missing.first() {
                    return Err(Error::new(ExitCode::RuntimeUnavailable, message));
                }
                if !names.is_empty() {
                    manifest["packages"] = json!(names);
                }
            }
            if let Some(repo) = repo {
                manifest["repo"] = json!(
                    std::fs::canonicalize(repo)
                        .map_err(|_| Error::invalid("cannot resolve repo"))?
                );
            }
            let (entry, types) = ts_signature(&code);
            manifest["original"]["entry"] = json!(entry);
            if let Some(types) = types {
                let args: Vec<_> = types.iter().map(ts_example).collect();
                manifest["inputs"]["types"] = json!(types);
                manifest["inputs"]["cases"] = json!([{"args":args}]);
            }
        }
        Language::Python => {
            let metadata = python.as_ref().unwrap();
            let (declaration, types) = match python_signature {
                Some(value) => value,
                None => metadata.scaffold(&code, None)?,
            };
            let args: Vec<_> = types.iter().map(ts_example).collect();
            manifest["python"] = json!({"interpreter":metadata.selected});
            manifest["original"]["entry"] = declaration.entry.into();
            manifest["inputs"]["types"] = json!(types);
            manifest["inputs"]["cases"] = json!([{"args":args}]);
            manifest["inputs"]["generated_sizes"] = json!([10, 100, 1000]);
            if let Some(repo) = repo {
                manifest["repo"] = json!(
                    std::fs::canonicalize(repo)
                        .map_err(|_| Error::invalid("cannot resolve repo"))?
                );
            }
        }
        Language::Sql => {
            let parameters = sql_parameters(&code)?;
            let args: Vec<_> = parameters
                .iter()
                .map(|t| match t["type"].as_str().unwrap() {
                    "text" => json!("example"),
                    "timestamptz" => json!("2024-01-01T00:00:00Z"),
                    _ => json!(1),
                })
                .collect();
            let jitter = vec![1; args.len()];
            let scales: Vec<_> = [10, 1000, 100000]
                .into_iter()
                .map(|size| json!({"size":size,"args":args,"jitter":jitter}))
                .collect();
            manifest["postgres"] =
                json!({"template":"snail_tpl_example","parameters":parameters,"scales":scales});
            manifest["inputs"]["cases"] = json!([{"args":args}]);
        }
    }
    // Reuse strict range and schema gates. This never executes source code.
    crate::manifest::parse_with_base(
        &serde_json::to_vec(&manifest).map_err(|e| Error::internal("serialize scaffold", e))?,
        Path::new("."),
    )?;
    Ok(manifest)
}

fn ts_signature(code: &str) -> (String, Option<Vec<Value>>) {
    let masked = crate::manifest::mask_literals_and_comments(code);
    let text = masked
        .trim()
        .strip_prefix("async ")
        .unwrap_or(masked.trim());
    let (name, params) = if let Some(rest) = text.strip_prefix("function ") {
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || "_$".contains(*c))
            .collect();
        let params = rest
            .find('(')
            .and_then(|i| rest[i + 1..].find(')').map(|end| &rest[i + 1..i + 1 + end]));
        (name, params)
    } else if let Some(rest) = ["const ", "let ", "var "]
        .iter()
        .find_map(|p| text.strip_prefix(p))
    {
        let Some((binding, expr)) = rest.split_once('=') else {
            return ("f".into(), None);
        };
        let name = binding.split(':').next().unwrap_or("").trim().to_owned();
        let expr = expr.trim().strip_prefix("async ").unwrap_or(expr.trim());
        let params = if expr.starts_with('(') {
            expr.find(')').map(|i| &expr[1..i])
        } else {
            expr.split_once("=>").map(|(p, _)| p.trim())
        };
        (name, params)
    } else {
        return ("f".into(), None);
    };
    let name = if crate::manifest::is_identifier(&name) {
        name
    } else {
        "f".into()
    };
    let types = params.and_then(|params| {
        if params.trim().is_empty() {
            return Some(Vec::new());
        }
        params
            .split(',')
            .map(|p| {
                let (name, ty) = p.trim().split_once(':')?;
                if !crate::manifest::is_identifier(name.trim()) {
                    return None;
                }
                simple_ts_type(ty.trim())
            })
            .collect()
    });
    (name, types)
}
fn simple_ts_type(ty: &str) -> Option<Value> {
    let mut base = ty;
    let mut arrays = 0;
    while let Some(inner) = base.strip_suffix("[]") {
        arrays += 1;
        if arrays > 4 {
            return None;
        }
        base = inner.trim();
    }
    if !matches!(base, "number" | "string" | "boolean") {
        return None;
    }
    let mut value = json!({"type":base});
    for _ in 0..arrays {
        value = json!({"type":"array","items":value});
    }
    Some(value)
}
fn ts_example(ty: &Value) -> Value {
    match ty["type"].as_str().unwrap() {
        "number" => json!(1),
        "string" => json!("example"),
        "boolean" => json!(true),
        "array" => json!([ts_example(&ty["items"])]),
        _ => Value::Null,
    }
}
fn sql_parameters(code: &str) -> Result<Vec<Value>, Error> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens: Vec<_> = Tokenizer::new(&sqlparser::dialect::PostgreSqlDialect {}, code)
        .tokenize()
        .map_err(|_| Error::invalid("cannot tokenize SQL scaffold"))?
        .into_iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    let mut parameters = std::collections::BTreeMap::new();
    for (i, t) in tokens.iter().enumerate() {
        if let Token::Placeholder(s) = t {
            let n: usize = s
                .strip_prefix('$')
                .and_then(|s| s.parse().ok())
                .filter(|n| (1..=16).contains(n))
                .ok_or_else(|| Error::invalid("SQL scaffold supports $1..$16 parameters"))?;
            let ty = match (tokens.get(i + 1), tokens.get(i + 2)) {
                (Some(Token::DoubleColon), Some(Token::Word(w))) => {
                    match w.value.to_ascii_lowercase().as_str() {
                        "int" | "integer" | "int4" => "int",
                        "bigint" | "int8" => "bigint",
                        "numeric" | "decimal" => "numeric",
                        "text" => "text",
                        "timestamptz" => "timestamptz",
                        _ => "int",
                    }
                }
                _ => "int",
            };
            parameters.entry(n).or_insert(ty);
        }
    }
    let count = parameters.keys().next_back().copied().unwrap_or(0);
    Ok((1..=count)
        .map(|i| json!({"type":parameters.get(&i).copied().unwrap_or("int")}))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simple_signatures_and_sql_literals() {
        let (entry, types) =
            ts_signature("function sum(xs: number[], label: string, ok: boolean){return 1}");
        assert_eq!(entry, "sum");
        assert_eq!(types.unwrap().len(), 3);
        assert!(ts_signature("const f = (x: unknown) => x").1.is_none());
        assert_eq!(
            sql_parameters("SELECT '$99', $2::text, $1::bigint -- $90").unwrap(),
            json!([{"type":"bigint"},{"type":"text"}])
                .as_array()
                .unwrap()
                .clone()
        );
    }
}
