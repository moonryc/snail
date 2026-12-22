//! Small proposals, never a trusted execution path. Each rule sees only the original.
use crate::{
    error::Error,
    manifest::{Candidate, Manifest, ParsedManifest, Source, TypeDescription},
};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sqlparser::{
    ast::{self, Expr, SetExpr, Statement, VisitMut, VisitorMut},
    dialect::PostgreSqlDialect,
    parser::Parser,
};
use std::ops::ControlFlow;

mod keyset;
pub(crate) use keyset::Preconditions as KeysetPreconditions;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Switch {
    On,
    Off,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub enabled: bool,
    pub unique_keys: Vec<UniqueKey>,
    pub disabled_rules: Vec<String>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: true,
            unique_keys: vec![],
            disabled_rules: vec![],
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UniqueKey {
    pub table: String,
    pub column: String,
}
impl Options {
    pub fn validate(&self) -> Result<(), Error> {
        if self.disabled_rules.len() > RULES.len()
            || self
                .disabled_rules
                .iter()
                .any(|r| !RULES.contains(&r.as_str()))
        {
            return Err(Error::invalid(
                "known_fixes.disabled_rules must name known rules (at most five)",
            ));
        }
        if self.unique_keys.len() > 16
            || self
                .unique_keys
                .iter()
                .any(|k| !identifier(&k.table) || !identifier(&k.column))
        {
            return Err(Error::invalid(
                "known_fixes.unique_keys: <=16 unquoted lowercase table/column pairs required",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct RuleReport {
    pub rule: &'static str,
    pub status: &'static str,
    pub reason: String,
    pub candidate_id: Option<String>,
}
const RULES: [&str; 5] = [
    "await-loop",
    "batch-mock",
    "offset-keyset",
    "in-any",
    "keyset-row-compare",
];
pub fn generate(parsed: &mut ParsedManifest, switch: Switch) {
    // Idempotent: do not add a second copy if a library caller invokes us twice.
    if !parsed.known_fix_rules.is_empty() {
        return;
    }
    for rule in RULES {
        let mut keyset = None;
        let proposal = if matches!(switch, Switch::Off)
            || !parsed.manifest.known_fixes.enabled
            || parsed
                .manifest
                .known_fixes
                .disabled_rules
                .iter()
                .any(|r| r == rule)
        {
            Err("disabled by CLI or manifest".into())
        } else if parsed.manifest.candidates.len() >= 16 {
            Err("candidate capacity (16) reached".into())
        } else if parsed
            .manifest
            .candidates
            .iter()
            .any(|c| c.id == format!("kf:{rule}"))
        {
            Err("candidate id already present".into())
        } else {
            match rule {
                "await-loop" => js_loop(&parsed.manifest, false),
                "batch-mock" => js_loop(&parsed.manifest, true),
                "offset-keyset" => offset(&parsed.manifest),
                "in-any" => in_any(&parsed.manifest),
                "keyset-row-compare" => {
                    keyset::propose(&parsed.manifest).map(|(code, preconditions)| {
                        keyset = Some(preconditions);
                        (code, false)
                    })
                }
                _ => unreachable!(),
            }
        };
        let (status, reason, candidate_id) = match proposal {
            Ok((code, packed)) => {
                let id = format!("kf:{rule}");
                let needs_schema = keyset.is_some();
                parsed.manifest.candidates.push(Candidate {
                    id: id.clone(),
                    code,
                    source: Source::KnownFix,
                    sql_pack: packed,
                    sql_keyset: keyset,
                });
                if needs_schema {
                    (
                        "skipped",
                        "skipped: NOT NULL schema preconditions have not been checked".into(),
                        None,
                    )
                } else {
                    (
                        "applied",
                        "proposed; must pass ordinary candidate checks".into(),
                        Some(id),
                    )
                }
            }
            Err(reason) => ("skipped", format!("skipped: {reason}"), None),
        };
        parsed.known_fix_rules.push(RuleReport {
            rule,
            status,
            reason,
            candidate_id,
        });
    }
}
fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !s.as_bytes()[0].is_ascii_digit()
}
fn js_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
        && !s.as_bytes()[0].is_ascii_digit()
}
// Whitespace-insensitive tokens, deliberately rejecting strings/comments/templates,
// operators, escapes, and non-ASCII identifiers rather than guessing their meaning.
fn js_tokens(s: &str) -> Result<Vec<&str>, String> {
    let mut result = vec![];
    let mut i = 0;
    while i < s.len() {
        let b = s.as_bytes()[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            while i < s.len()
                && (s.as_bytes()[i].is_ascii_alphanumeric() || b"_$".contains(&s.as_bytes()[i]))
            {
                i += 1;
            }
        } else if !b"(){}[].,;:=<>".contains(&b) {
            return Err(
                "unsupported token; only the documented straight-line loop is recognized".into(),
            );
        }
        result.push(&s[start..i]);
    }
    Ok(result)
}
fn array_argument(m: &Manifest, i: usize) -> bool {
    match m.inputs.types.as_ref().and_then(|ts| ts.get(i)) {
        Some(TypeDescription::Array { .. }) => true,
        None => m
            .inputs
            .cases
            .first()
            .and_then(|c| c.args.get(i))
            .is_some_and(serde_json::Value::is_array),
        _ => false,
    }
}
fn js_loop(m: &Manifest, batch: bool) -> Result<(String, bool), String> {
    if matches!(m.language.as_str(), "sql" | "sqlite") {
        return Err("requires TS/JS".into());
    }
    let t = js_tokens(&m.original.code)?;
    let open = t.iter().position(|s| *s == "{").ok_or("no function body")?;
    if t.get(0..3)
        != Some(
            &[
                "async",
                "function",
                m.original.entry.as_deref().unwrap_or(""),
            ][..],
        )
        || t.get(3) != Some(&"(")
    {
        return Err("requires one async function declaration".into());
    }
    let close = t
        .iter()
        .position(|s| *s == ")")
        .ok_or("no parameter list")?;
    let mut params = vec![];
    for p in t[4..close].split(|s| *s == ",") {
        let Some(name) = p.first().filter(|s| js_ident(s)) else {
            return Err("requires simple parameters".into());
        };
        if p.len() > 1
            && (p[1] != ":"
                || p[2..]
                    .iter()
                    .any(|s| !js_ident(s) && !["[", "]"].contains(s)))
        {
            return Err("unsupported parameter annotation".into());
        }
        params.push(*name);
    }
    let ordinary = m.inputs.types.as_ref().map_or_else(
        || m.inputs.cases.first().map_or(0, |c| c.args.len()),
        Vec::len,
    );
    if params.len() != ordinary + m.mocks.len()
        || params[ordinary..]
            .iter()
            .zip(&m.mocks)
            .any(|(p, m)| *p != m.name)
    {
        return Err("function parameters must match ordinary inputs followed by mock names in manifest order".into());
    }
    // The only body admitted is a new local output array, one for-of whose
    // only effect is pushing one awaited independent call, then return output.
    // Optional semicolons only at the three grammar statement boundaries.
    // Never erase separators within an expression (e.g. out.push; (await ...)).
    let mut b = t[open + 1..].to_vec();
    for boundary in [vec!["[", "]"], vec![")", ")"], vec!["return"]] {
        let position = if boundary == ["return"] {
            b.iter().position(|s| *s == "return").map(|i| i + 2)
        } else {
            b.windows(2).position(|w| w == boundary).map(|i| i + 2)
        };
        if let Some(i) = position
            && b.get(i) == Some(&";")
        {
            b.remove(i);
        }
    }
    if b.len() != 27 && b.len() != 29 {
        return Err(
            "requires independent push(await dep(item)) loop with no other statements".into(),
        );
    }
    let out = b[1];
    let item = b[8];
    let xs = b[10];
    let prefix = [
        "const", out, "=", "[", "]", "for", "(", "const", item, "of", xs, ")", "{", out, ".",
        "push", "(", "await",
    ];
    // Indexes above intentionally derive variable positions from the grammar.
    if b.get(..18) != Some(&prefix[..]) {
        return Err("cross-iteration dependency or unsupported loop body".into());
    }
    let (dep, tail_start) = if b.get(18..21) == Some(&["Promise", ".", "resolve"][..]) {
        ("Promise.resolve", 21)
    } else {
        (b[18], 19)
    };
    let tail = ["(", item, ")", ")", "}", "return", out, "}"];
    if b.get(tail_start..) != Some(&tail[..])
        || !js_ident(item)
        || !js_ident(out)
        || item == out
        || params.contains(&item)
        || params.contains(&out)
        || (params.contains(&"Promise") || params.contains(&"Array"))
    {
        return Err("cross-iteration dependency or unsupported expression".into());
    }
    let arg = params
        .iter()
        .position(|s| *s == xs)
        .ok_or("loop collection is not an argument")?;
    if !array_argument(m, arg) {
        return Err("loop argument must have an unwrapped array input type".into());
    }
    let scalar = m
        .mocks
        .iter()
        .find(|mock| mock.name == dep && mock.asynchronous && mock.batch_of.is_none());
    if dep != "Promise.resolve" && (scalar.is_none() || !params.contains(&dep)) {
        return Err("await target must be Promise.resolve or an injected async scalar mock".into());
    }
    let expression = if batch {
        let target = m
            .mocks
            .iter()
            .find(|mock| mock.batch_of.as_deref() == Some(dep))
            .ok_or("no declared batch_of variant for this dependency")?;
        if !params.contains(&target.name.as_str()) {
            return Err("batch mock is not an injected function parameter".into());
        }
        format!("{}({xs})", target.name)
    } else {
        format!("Promise.all(Array.from({xs}, {item} => {dep}({item})))")
    };
    let body = m.original.code.find('{').unwrap();
    Ok((
        format!(
            "{}{{ return await {expression}; }}",
            &m.original.code[..body]
        ),
        false,
    ))
}
fn query(m: &Manifest) -> Result<Box<ast::Query>, String> {
    if m.language != "sql" {
        return Err("requires SQL".into());
    }
    let mut statements = Parser::parse_sql(&PostgreSqlDialect {}, &m.original.code)
        .map_err(|_| "SQL parse failed")?;
    if statements.len() != 1 {
        return Err("requires one SELECT".into());
    }
    match statements.remove(0) {
        Statement::Query(q) => Ok(q),
        _ => Err("requires SELECT".into()),
    }
}
fn offset(m: &Manifest) -> Result<(String, bool), String> {
    let q = query(m)?;
    let SetExpr::Select(s) = &*q.body else {
        return Err("requires plain SELECT".into());
    };
    let Some(ast::LimitClause::LimitOffset {
        offset: Some(off), ..
    }) = &q.limit_clause
    else {
        return Err("no OFFSET".into());
    };
    let sql = q.to_string();
    let (head, rest) = sql
        .split_once(" ORDER BY ")
        .ok_or("requires ORDER BY on a declared unique NOT NULL key")?;
    let (sort, rest) = rest
        .split_once(" LIMIT ")
        .ok_or("requires LIMIT before OFFSET")?;
    let (limit, offset) = rest
        .split_once(" OFFSET ")
        .ok_or("unsupported OFFSET syntax")?;
    let Some((_, table)) = head.rsplit_once(" FROM ") else {
        return Err("requires one unaliased table".into());
    };
    let key = sort.strip_suffix(" ASC").unwrap_or(sort);
    if !identifier(table)
        || !identifier(key)
        || !m
            .known_fixes
            .unique_keys
            .iter()
            .any(|k| k.table == table && k.column == key)
    {
        return Err("ORDER BY key is not declared unique and NOT NULL for this table".into());
    }
    let projected = s.projection.iter().all(|p| {
        matches!(
            p,
            ast::SelectItem::UnnamedExpr(Expr::Identifier(_)) | ast::SelectItem::Wildcard(_)
        )
    });
    let projection = s
        .projection
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if !projected
        || head != format!("SELECT {projection} FROM {table}")
        || offset != off.value.to_string()
        || !limit.bytes().all(|b| b.is_ascii_digit())
        || !limit.parse::<u64>().is_ok_and(|n| n > 0)
        || q.with.is_some()
    {
        return Err(
            "requires column-only SELECT without filters/joins/grouping and a literal LIMIT".into(),
        );
    }
    // Seek the exact boundary with an index-only offset subquery; NEVER assume
    // id == row number. Gaps, negative keys, arbitrary offsets are preserved.
    Ok((
        format!(
            "{head} WHERE {key} >= (SELECT {key} FROM {table} ORDER BY {key} LIMIT 1 OFFSET {offset}) ORDER BY {sort} LIMIT {limit}"
        ),
        false,
    ))
}
fn in_any(m: &Manifest) -> Result<(String, bool), String> {
    let mut q = query(m)?;
    struct Rewrite {
        count: usize,
        packed: bool,
        parameters: usize,
        homogeneous: bool,
        array_input: bool,
    }
    impl VisitorMut for Rewrite {
        type Break = String;
        fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<String> {
            if let Expr::InSubquery {
                expr,
                subquery,
                negated: false,
            } = e
                && self.array_input
                && subquery.to_string() == "SELECT unnest($1)"
            {
                let sql = format!("SELECT {expr} = ANY($1)");
                let parsed = Parser::parse_sql(&PostgreSqlDialect {}, &sql).unwrap();
                if let Statement::Query(q) = &parsed[0]
                    && let SetExpr::Select(s) = &*q.body
                    && let ast::SelectItem::UnnamedExpr(new) = &s.projection[0]
                {
                    *e = new.clone();
                    self.count += 1;
                }
                return ControlFlow::Continue(());
            }

            if let Expr::InList {
                expr,
                list,
                negated: false,
            } = e
            {
                if list.len() < 2 {
                    return ControlFlow::Continue(());
                }
                let params=list.iter().enumerate().all(|(i,e)| matches!(e, Expr::Value(v) if matches!(&v.value,ast::Value::Placeholder(p) if p==&format!("${}",i+1))));
                let literals = list.iter().all(
                    |e| matches!(e,Expr::Value(v) if matches!(v.value,ast::Value::Number(..))),
                );
                if !(literals || (params && self.homogeneous && list.len() == self.parameters)) {
                    return ControlFlow::Continue(());
                }
                self.count += 1;
                self.packed = params;
                let right = if params {
                    "$1".into()
                } else {
                    format!(
                        "ARRAY[{}]",
                        list.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let sql = format!("SELECT {expr} = ANY({right})");
                let parsed = Parser::parse_sql(&PostgreSqlDialect {}, &sql).unwrap();
                if let Statement::Query(q) = &parsed[0]
                    && let SetExpr::Select(s) = &*q.body
                    && let ast::SelectItem::UnnamedExpr(new) = &s.projection[0]
                {
                    *e = new.clone();
                }
            }
            ControlFlow::Continue(())
        }
    }
    let pg = m.postgres.as_ref().unwrap();
    let types = pg
        .parameters
        .iter()
        .map(|p| serde_json::to_string(p).unwrap())
        .collect::<Vec<_>>();
    // Packing is internal binding metadata, never inferred from a source label.
    let homogeneous =
        !types.is_empty() && types.iter().all(|t| t == &types[0]) && !types[0].contains("array");
    let mut r = Rewrite {
        count: 0,
        packed: false,
        parameters: pg.parameters.len(),
        homogeneous,
        array_input: matches!(
            pg.parameters.first(),
            Some(crate::sql::ParameterType::Array { .. })
        ),
    };
    let _ = q.visit(&mut r);
    if r.count != 1 {
        return Err(
            "requires exactly one numeric literal IN list or homogeneous complete parameter list"
                .into(),
        );
    }
    let code = q.to_string();
    if r.packed {
        // No placeholders outside the rewritten list (nor repeated IN sites).
        let placeholders = code.match_indices('$').count();
        if placeholders != 1 {
            return Err("parameters are also used outside the IN list".into());
        }
    }
    Ok((code, r.packed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn js(code: &str) -> ParsedManifest {
        crate::manifest::parse(&serde_json::to_vec(&json!({"version":1,"language":"js","original":{"code":code,"entry":"f"},"candidates":[],"inputs":{"cases":[],"types":[{"type":"array","items":{"type":"number"}}]}})).unwrap()).unwrap()
    }
    #[test]
    fn independent_loop_and_dependency_skip() {
        let mut p = js(
            "async function f(xs) { const out=[]; for(const x of xs) { out.push(await Promise.resolve(x)); } return out; }",
        );
        generate(&mut p, Switch::On);
        assert_eq!(p.manifest.candidates.len(), 1, "{:?}", p.known_fix_rules);
        assert!(p.manifest.candidates[0].code.contains("Promise.all"));
        let mut p = js(
            "async function f(xs) { let n=0; const out=[]; for(const x of xs) { out.push(await Promise.resolve(n+=x)); } return out; }",
        );
        generate(&mut p, Switch::On);
        assert!(p.manifest.candidates.is_empty());
        assert!(
            p.known_fix_rules
                .iter()
                .all(|r| r.reason.starts_with("skipped:"))
        );
    }
    #[test]
    fn expression_statement_boundaries_are_preserved() {
        let mut p = js(
            "async function f(xs) { const out=[]; for(const x of xs) { out.push; (await Promise.resolve(x)); } return out; }",
        );
        generate(&mut p, Switch::On);
        assert!(p.manifest.candidates.is_empty());
    }
    #[test]
    fn sql_literal_lists_and_reused_parameters_are_conservative() {
        let make = |code: &str| {
            crate::manifest::parse(&serde_json::to_vec(&json!({"version":1,"language":"sql","original":{"code":code},"candidates":[],"inputs":{"cases":[]},"postgres":{"template":"snail_tpl_unit","parameters":[{"type":"int"},{"type":"int"}],"scales":[{"size":1,"args":[1,2],"jitter":[1,1]},{"size":2,"args":[1,2],"jitter":[1,1]},{"size":3,"args":[1,2],"jitter":[1,1]}]}})).unwrap()).unwrap()
        };
        let p = make("SELECT $1 IN (1, 2, 3) AND $2 > 0");
        let (code, packed) = in_any(&p.manifest).unwrap();
        assert!(code.contains("= ANY(ARRAY[1, 2, 3])"), "{code}");
        assert!(!packed);
        let p = make("SELECT 3 IN ($1,$2)");
        assert!(in_any(&p.manifest).unwrap().1);
        let p = make("SELECT $1 IN ($1,$2)");
        assert!(in_any(&p.manifest).unwrap_err().contains("outside"));
        let p = make("SELECT 3 NOT IN ($1,$2)");
        assert!(in_any(&p.manifest).is_err());
    }
    #[test]
    fn off_and_collisions_are_explicit_and_idempotent() {
        let mut p = js(
            "async function f(xs) { const out=[]; for(const x of xs) { out.push(await Promise.resolve(x)); } return out; }",
        );
        generate(&mut p, Switch::Off);
        generate(&mut p, Switch::On);
        assert_eq!(p.known_fix_rules.len(), 5);
        assert!(p.manifest.candidates.is_empty());
    }
}
