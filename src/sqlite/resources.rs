//! Pure resource-bound planning; does not call SQLite or start a worker.
//!
//! The owned worker must set each planned limit, read it back, and refuse any
//! mismatch before preparing user SQL. Deadlines and parent interruption remain
//! separate backstops. A limit failure is never an equivalent query outcome.

/// Conservative maximums, not user-adjustable increases.
pub const MAX_VALUE_BYTES: i32 = 32 * 1024 * 1024;
pub const MAX_SQL_BYTES: i32 = 256 * 1024;
pub const MAX_EXPR_DEPTH: i32 = 128;
pub const MAX_COMPOUND_SELECT: i32 = 32;
pub const MAX_VARIABLES: i32 = 64;
pub const MAX_HEAP_BYTES: i64 = 128 * 1024 * 1024;
pub const MAX_RESULT_ROWS: usize = 200_000;
pub const MAX_RESULT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_SCHEMA_FACT_BYTES: usize = 32 * 1024 * 1024;
pub const STATEMENT_TIMEOUT_MS: u64 = 500;
pub const CACHE_KIB: i32 = 1024;

/// Current SQLite connection limits, obtained with sqlite3_limit(..., -1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionLimits {
    pub length: i32,
    pub sql_length: i32,
    pub expression_depth: i32,
    pub compound_select: i32,
    pub variables: i32,
}

/// A zero or negative value is not sufficient proof that a setting is effective.
fn lower(current: i32, maximum: i32) -> Result<i32, &'static str> {
    if current <= 0 {
        return Err("SQLite limit unavailable or disabled");
    }
    Ok(current.min(maximum))
}

impl ConnectionLimits {
    pub fn bounded(self) -> Result<Self, &'static str> {
        Ok(Self {
            length: lower(self.length, MAX_VALUE_BYTES)?,
            sql_length: lower(self.sql_length, MAX_SQL_BYTES)?,
            expression_depth: lower(self.expression_depth, MAX_EXPR_DEPTH)?,
            compound_select: lower(self.compound_select, MAX_COMPOUND_SELECT)?,
            variables: lower(self.variables, MAX_VARIABLES)?,
        })
    }
}

/// sqlite3_hard_heap_limit64(-1) returns 0 for no current hard limit. Never
/// increase an existing positive limit; reject negative/unavailable readings.
pub fn bounded_heap(current: i64) -> Result<i64, &'static str> {
    if current < 0 {
        return Err("SQLite hard heap limit unavailable");
    }
    Ok(if current == 0 {
        MAX_HEAP_BYTES
    } else {
        current.min(MAX_HEAP_BYTES)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_only_decrease_and_disabled_depth_fails_closed() {
        let original = ConnectionLimits {
            length: 100,
            sql_length: i32::MAX,
            expression_depth: 5,
            compound_select: 500,
            variables: 7,
        };
        let bounded = original.bounded().unwrap();
        assert_eq!(bounded.length, 100);
        assert_eq!(bounded.sql_length, MAX_SQL_BYTES);
        assert_eq!(bounded.expression_depth, 5);
        assert_eq!(bounded.compound_select, MAX_COMPOUND_SELECT);
        assert_eq!(bounded.variables, 7);
        assert!(
            ConnectionLimits {
                expression_depth: 0,
                ..original
            }
            .bounded()
            .is_err()
        );
        assert!(
            ConnectionLimits {
                length: -1,
                ..original
            }
            .bounded()
            .is_err()
        );
        assert_eq!(bounded_heap(0), Ok(MAX_HEAP_BYTES));
        assert_eq!(bounded_heap(100), Ok(100));
        assert_eq!(bounded_heap(i64::MAX), Ok(MAX_HEAP_BYTES));
        assert!(bounded_heap(-1).is_err());
    }
}
