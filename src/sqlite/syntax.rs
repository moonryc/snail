//! Preliminary syntax screening, not statement authorization.
//!
//! SQLite's own prepare-tail/read-only checks and an authorizer are mandatory
//! after this precheck. Passing it does not establish determinism, read-only
//! behavior, safe functions, a valid row order, or complete SQL admission.

use sqlparser::ast::{Query, SetExpr, Statement, Visit, Visitor};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;
use std::ops::ControlFlow;

const MAX_SQL_BYTES: usize = 256 * 1024;

/// Refuse oversized, malformed, multiple, and non-query statements.
/// This deliberately establishes no authorization to execute the statement.
pub fn precheck(sql: &str) -> Result<(), &'static str> {
    inspect(sql).map(|_| ())
}

/// Syntactic observations only. An ORDER BY's presence never proves totality.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxFacts {
    pub outer_order_by: bool,
    pub outer_limit_or_offset: bool,
    pub nested_limit_or_offset: bool,
}

/// Find limit/offset clauses in the complete parsed query, including CTEs and
/// subqueries. The caller must refuse unproved subsets, including nested ones.
pub fn inspect(sql: &str) -> Result<SyntaxFacts, &'static str> {
    if sql.len() > MAX_SQL_BYTES {
        return Err("SQLite statement exceeds syntax limit");
    }
    // Some dialect-parser paths can panic on malformed input. An untrusted
    // statement must fail closed rather than taking down its caller.
    let parsed = std::panic::catch_unwind(|| Parser::parse_sql(&SQLiteDialect {}, sql))
        .map_err(|_| "invalid SQLite syntax")?
        .map_err(|_| "invalid SQLite syntax")?;
    match parsed.as_slice() {
        [Statement::Query(query)]
            if matches!(
                *query.body,
                SetExpr::Select(_) | SetExpr::Query(_) | SetExpr::SetOperation { .. }
            ) =>
        {
            let mut visitor = LimitVisitor {
                first: true,
                nested: false,
            };
            let _ = query.visit(&mut visitor);
            Ok(SyntaxFacts {
                outer_order_by: query.order_by.is_some(),
                outer_limit_or_offset: query.limit_clause.is_some() || query.fetch.is_some(),
                nested_limit_or_offset: visitor.nested,
            })
        }
        _ => Err("expected one SQLite query"),
    }
}

struct LimitVisitor {
    first: bool,
    nested: bool,
}
impl Visitor for LimitVisitor {
    type Break = ();
    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if self.first {
            self.first = false;
        } else if query.limit_clause.is_some() || query.fetch.is_some() {
            self.nested = true;
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::{inspect, precheck};

    #[test]
    fn reports_outer_and_nested_limits_without_claiming_total_order() {
        let outer = inspect("SELECT id FROM t ORDER BY id LIMIT 1").unwrap();
        assert!(outer.outer_order_by && outer.outer_limit_or_offset);
        assert!(!outer.nested_limit_or_offset);
        let nested = inspect("WITH q AS (SELECT id FROM t LIMIT 1) SELECT id FROM q").unwrap();
        assert!(nested.nested_limit_or_offset);
        assert!(!nested.outer_limit_or_offset);
        let plain = inspect("SELECT id FROM t ORDER BY id").unwrap();
        assert!(
            plain.outer_order_by && !plain.outer_limit_or_offset && !plain.nested_limit_or_offset
        );
    }

    #[test]
    fn query_syntax_precheck_is_not_authorization() {
        assert!(precheck("SELECT 1").is_ok());
        assert!(precheck("WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        // This function checks syntax, not deterministic-function admission.
        assert!(precheck("SELECT random()").is_ok());
        for sql in [
            "",
            "SELECT 1; SELECT 2",
            "PRAGMA user_version",
            "DELETE FROM t",
            "SELECT (",
        ] {
            assert!(precheck(sql).is_err(), "{sql}");
        }
        assert!(precheck(&" ".repeat(256 * 1024 + 1)).is_err());
    }
}
