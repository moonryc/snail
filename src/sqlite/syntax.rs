//! Preliminary syntax screening, not statement authorization.
//!
//! SQLite's own prepare-tail/read-only checks and an authorizer are mandatory
//! after this precheck. Passing it does not establish determinism, read-only
//! behavior, safe functions, a valid row order, or complete SQL admission.

use sqlparser::ast::{SetExpr, Statement};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

const MAX_SQL_BYTES: usize = 256 * 1024;

/// Refuse oversized, malformed, multiple, and non-query statements.
/// This deliberately establishes no authorization to execute the statement.
pub fn precheck(sql: &str) -> Result<(), &'static str> {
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
            Ok(())
        }
        _ => Err("expected one SQLite query"),
    }
}

#[cfg(test)]
mod tests {
    use super::precheck;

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
