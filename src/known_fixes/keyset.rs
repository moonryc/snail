//! Conservative lexicographic cursor recognition; schema admission happens on the clone.
use super::{identifier, query};
use crate::manifest::Manifest;
use sqlparser::ast::{BinaryOperator as Op, Expr, OrderByKind, SetExpr, Value};

#[derive(Clone, Debug)]
pub(crate) struct Preconditions {
    pub table: String,
    pub columns: Vec<String>,
}

fn unnest(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(e) => unnest(e),
        e => e,
    }
}

// At most three disjuncts, three conjuncts each. Distribute factored chains,
// but never expand arbitrary boolean expressions exponentially.
fn terms(e: &Expr, depth: usize) -> Result<Vec<Vec<&Expr>>, String> {
    let shape = || "requires a two- or three-column lexicographic OR chain".to_owned();
    if depth > 32 {
        return Err(shape());
    }
    match unnest(e) {
        Expr::BinaryOp { left, op, right } if matches!(op, Op::Or | Op::And) => {
            let left = terms(left, depth + 1)?;
            let right = terms(right, depth + 1)?;
            let result = if *op == Op::Or {
                if left.len() + right.len() > 3 {
                    return Err(shape());
                }
                [left, right].concat()
            } else {
                if left.len() * right.len() > 3 {
                    return Err(shape());
                }
                let mut result = Vec::new();
                for a in &left {
                    for b in &right {
                        if a.len() + b.len() > 3 {
                            return Err(shape());
                        }
                        result.push([a.as_slice(), b.as_slice()].concat());
                    }
                }
                result
            };
            Ok(result)
        }
        e => Ok(vec![vec![e]]),
    }
}

#[derive(PartialEq)]
struct Comparison {
    column: String,
    parameter: String,
    op: Op,
}
fn reverse(op: &Op) -> Option<Op> {
    Some(match op {
        Op::Eq => Op::Eq,
        Op::Gt => Op::Lt,
        Op::GtEq => Op::LtEq,
        Op::Lt => Op::Gt,
        Op::LtEq => Op::GtEq,
        _ => return None,
    })
}
fn comparison(e: &Expr) -> Result<Comparison, String> {
    let shape = || "requires simple column/parameter comparisons".to_owned();
    let Expr::BinaryOp { left, op, right } = unnest(e) else {
        return Err(shape());
    };
    let pair = |a: &Expr, b: &Expr| match (unnest(a), unnest(b)) {
        (Expr::Identifier(column), Expr::Value(value))
            if column.quote_style.is_none() && identifier(&column.value) =>
        {
            match &value.value {
                Value::Placeholder(p) if p.starts_with('$') => {
                    Some((column.value.clone(), p.clone()))
                }
                _ => None,
            }
        }
        _ => None,
    };
    let (column, parameter, op) = if let Some((column, parameter)) = pair(left, right) {
        reverse(op).ok_or_else(shape)?;
        (column, parameter, op.clone())
    } else if let Some((column, parameter)) = pair(right, left) {
        (column, parameter, reverse(op).ok_or_else(shape)?)
    } else {
        return Err(shape());
    };
    Ok(Comparison {
        column,
        parameter,
        op,
    })
}

pub(super) fn propose(m: &Manifest) -> Result<(String, Preconditions), String> {
    let mut q = query(m)?;
    let SetExpr::Select(s) = &mut *q.body else {
        return Err("requires plain SELECT".into());
    };
    let table = s
        .from
        .first()
        .map(|t| t.relation.to_string())
        .unwrap_or_default();
    if q.with.is_some() || s.from.len() != 1 || !s.from[0].joins.is_empty() || !identifier(&table) {
        return Err("requires one unaliased table without CTEs or joins".into());
    }
    let selection = s
        .selection
        .as_ref()
        .ok_or("requires a keyset WHERE OR chain")?;
    let mut branches = terms(selection, 0)?;
    if !(2..=3).contains(&branches.len()) {
        return Err("requires a two- or three-column lexicographic OR chain".into());
    }
    branches.sort_by_key(Vec::len);
    let mut keys: Vec<Comparison> = Vec::new();
    for (i, branch) in branches.iter().enumerate() {
        if branch.len() != i + 1 {
            return Err("requires complete equality prefixes in the OR chain".into());
        }
        let comparisons = branch
            .iter()
            .map(|e| comparison(e))
            .collect::<Result<Vec<_>, _>>()?;
        let mut inequalities = comparisons.iter().filter(|c| c.op != Op::Eq);
        let next = inequalities
            .next()
            .ok_or("requires one inequality per OR branch")?;
        if inequalities.next().is_some()
            || comparisons.iter().filter(|c| c.op == Op::Eq).count() != i
        {
            return Err("requires one inequality per OR branch".into());
        }
        for key in &keys {
            if comparisons
                .iter()
                .filter(|c| {
                    c.op == Op::Eq && c.column == key.column && c.parameter == key.parameter
                })
                .count()
                != 1
            {
                return Err("requires matching column/parameter equality prefixes".into());
            }
        }
        if keys.iter().any(|k| k.column == next.column) {
            return Err("requires distinct keyset columns".into());
        }
        keys.push(Comparison {
            column: next.column.clone(),
            parameter: next.parameter.clone(),
            op: next.op.clone(),
        });
    }
    let ascending = matches!(keys[0].op, Op::Gt | Op::GtEq);
    if keys
        .iter()
        .any(|k| matches!(k.op, Op::Gt | Op::GtEq) != ascending)
    {
        return Err("all keyset comparisons must have the same direction".into());
    }
    if keys[..keys.len() - 1]
        .iter()
        .any(|k| matches!(k.op, Op::GtEq | Op::LtEq))
    {
        return Err(
            "requires strict prefix inequalities; only the final column may be inclusive".into(),
        );
    }
    let Some(order) = &q.order_by else {
        return Err("requires ORDER BY matching keyset columns and directions".into());
    };
    let OrderByKind::Expressions(order) = &order.kind else {
        return Err("requires ORDER BY matching keyset columns and directions".into());
    };
    if order.len() != keys.len() || order.iter().zip(&keys).any(|(o, k)| {
        !matches!(&o.expr, Expr::Identifier(c) if c.quote_style.is_none() && c.value == k.column)
            || o.options.asc.unwrap_or(true) != ascending
            || o.with_fill.is_some()
    }) {
        return Err("requires ORDER BY matching keyset columns and directions".into());
    }
    let columns = keys.iter().map(|k| k.column.clone()).collect::<Vec<_>>();
    let parameters = keys
        .iter()
        .map(|k| k.parameter.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    // Parse only the new predicate; retain every other original AST clause.
    let predicate = format!(
        "SELECT ({}) {} ({parameters})",
        columns.join(", "),
        keys.last().unwrap().op
    );
    let mut predicate =
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &predicate)
            .map_err(|_| "row predicate parse failed")?;
    let sqlparser::ast::Statement::Query(predicate) = predicate.remove(0) else {
        unreachable!()
    };
    let SetExpr::Select(predicate) = *predicate.body else {
        unreachable!()
    };
    let sqlparser::ast::SelectItem::UnnamedExpr(expr) = &predicate.projection[0] else {
        unreachable!()
    };
    s.selection = Some(expr.clone());
    Ok((q.to_string(), Preconditions { table, columns }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest(code: &str) -> crate::manifest::ParsedManifest {
        crate::manifest::parse(
            &serde_json::to_vec(&json!({
                "version":1,"language":"sql","original":{"code":code},"candidates":[],
                "inputs":{"cases":[]},"postgres":{"template":"snail_tpl_rows",
                "parameters":[{"type":"int"},{"type":"int"},{"type":"int"}],
                "scales":[{"size":1,"args":[1,2,3],"jitter":[1,1,1]},
                    {"size":2,"args":[2,3,4],"jitter":[1,1,1]},
                    {"size":3,"args":[3,4,5],"jitter":[1,1,1]}]}
            }))
            .unwrap(),
        )
        .unwrap()
    }
    fn code(predicate: &str, order: &str) -> String {
        format!("SELECT a, b, c FROM entries WHERE {predicate} ORDER BY {order} LIMIT 20")
    }

    #[test]
    fn strict_inclusive_mirrored_two_and_three_columns() {
        for (strict, inclusive, mirrored_strict, mirrored_inclusive, direction) in [
            (">", ">=", "<", "<=", "ASC"),
            ("<", "<=", ">", ">=", "DESC"),
        ] {
            for (last, mirrored_last) in
                [(strict, mirrored_strict), (inclusive, mirrored_inclusive)]
            {
                for mirrored in [false, true] {
                    for count in [2, 3] {
                        let cmp = |column: &str, parameter: usize, op: &str, reverse: &str| {
                            if mirrored {
                                format!("${parameter} {reverse} {column}")
                            } else {
                                format!("{column} {op} ${parameter}")
                            }
                        };
                        let a = cmp("a", 1, strict, mirrored_strict);
                        let b = cmp(
                            "b",
                            2,
                            if count == 2 { last } else { strict },
                            if count == 2 {
                                mirrored_last
                            } else {
                                mirrored_strict
                            },
                        );
                        let c = cmp("c", 3, last, mirrored_last);
                        let predicate = if count == 2 {
                            format!("{a} OR (a = $1 AND {b})")
                        } else {
                            format!("{a} OR (a = $1 AND ({b} OR (b = $2 AND {c})))")
                        };
                        let columns = if count == 2 { "a, b" } else { "a, b, c" };
                        let parameters = if count == 2 { "$1, $2" } else { "$1, $2, $3" };
                        let order = columns
                            .split(", ")
                            .map(|c| format!("{c} {direction}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let p = manifest(&code(&predicate, &order));
                        let (rewrite, preconditions) = propose(&p.manifest).unwrap();
                        assert!(
                            rewrite.contains(&format!("({columns}) {last} ({parameters})")),
                            "{rewrite}"
                        );
                        assert_eq!(preconditions.columns.len(), count);
                        assert_eq!(preconditions.table, "entries");
                        assert!(rewrite.ends_with("LIMIT 20"));
                    }
                }
            }
        }
        let p = manifest(&code(
            "(a=$1 AND b=$2 AND c>$3) OR a>$1 OR (b>$2 AND $1=a)",
            "a,b,c",
        ));
        assert!(
            propose(&p.manifest)
                .unwrap()
                .0
                .contains("(a, b, c) > ($1, $2, $3)")
        );
    }

    #[test]
    fn refuses_incomplete_or_unsafe_shapes_with_specific_reasons() {
        for (predicate, order, reason) in [
            ("a > $1", "a,b", "two- or three-column"),
            ("a>$1 OR b>$2", "a,b", "equality prefixes"),
            (
                "a>$1 OR (a=$2 AND b>$2)",
                "a,b",
                "matching column/parameter",
            ),
            ("a>$1 OR (a=$1 AND a>$2)", "a,b", "distinct"),
            ("a>$1 OR (a=$1 AND b<$2)", "a,b DESC", "same direction"),
            ("a>=$1 OR (a=$1 AND b>$2)", "a,b", "strict prefix"),
            ("a<$1 OR (a=$1 AND b<=$2)", "a,b", "ORDER BY"),
            ("a>$1 OR (a=$1 AND b>$2)", "b,a", "ORDER BY"),
            ("a>$1 OR (a=$1 AND b>$2)", "a,b,c", "ORDER BY"),
            ("a>$1 OR (a=$1 AND b>$2)", "a,b DESC", "ORDER BY"),
            ("a>$1 OR (a=$1 AND b>$2)", "a,lower(b)", "ORDER BY"),
            (
                "a>$1 OR (a=$1 AND b+1>$2)",
                "a,b",
                "simple column/parameter",
            ),
            (
                "a>$1 OR (a=$1 AND b>$2 AND c>$3)",
                "a,b,c",
                "equality prefixes",
            ),
            (
                "a>$1 OR (a=$1 AND b>$2) OR (a=$1 AND b=$2 AND c>$3) OR c=$3",
                "a,b,c",
                "two- or three-column",
            ),
            ("a=$1 OR (a=$1 AND b>$2)", "a,b", "one inequality"),
        ] {
            let p = manifest(&code(predicate, order));
            assert!(
                propose(&p.manifest).unwrap_err().contains(reason),
                "{predicate}"
            );
        }
        for (sql, reason) in [
            (
                "SELECT a,b FROM entries WHERE a>$1 OR (a=$1 AND b>$2)",
                "ORDER BY",
            ),
            ("SELECT a,b FROM entries ORDER BY a,b", "WHERE"),
            (
                "SELECT a,b FROM entries e WHERE a>$1 OR (a=$1 AND b>$2) ORDER BY a,b",
                "one unaliased table",
            ),
            (
                "WITH entries AS (SELECT a,b FROM other_entries) SELECT a,b FROM entries WHERE a>$1 OR (a=$1 AND b>$2) ORDER BY a,b",
                "without CTEs",
            ),
        ] {
            let p = manifest(sql);
            assert!(propose(&p.manifest).unwrap_err().contains(reason), "{sql}");
        }
    }

    #[test]
    fn schema_is_required_before_rule_can_report_applied() {
        let mut p = manifest(&code("a>$1 OR (a=$1 AND b>$2)", "a,b"));
        super::super::generate(&mut p, super::super::Switch::On);
        let rule = p
            .known_fix_rules
            .iter()
            .find(|r| r.rule == "keyset-row-compare")
            .unwrap();
        assert_eq!(rule.status, "skipped");
        assert!(rule.reason.contains("not been checked"));
        assert!(rule.candidate_id.is_none());
        assert!(p.manifest.candidates[0].sql_keyset.is_some());
    }
}
