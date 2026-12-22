//! Pure preliminary policy for SQLite authorizer events.
//!
//! This is not a complete admission decision and is not installed on a
//! connection. Before enabling execution, the worker must also reject virtual
//! tables and unsafe schema objects, perform syntax/prepare-tail and read-only
//! checks, and enforce OS capabilities and resource limits. Apply this policy
//! to prepare-time events for both outer statements and referenced views.

use libsqlite3_sys as ffi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Allow,
    Deny,
}

/// A deliberately narrow list of deterministic built-in SQLite functions.
/// No UDFs may be registered on the candidate connection.
fn allowed_function(name: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "abs",
        "avg",
        "coalesce",
        "count",
        "hex",
        "ifnull",
        "length",
        "lower",
        "ltrim",
        "max",
        "min",
        "nullif",
        "replace",
        "round",
        "rtrim",
        "substr",
        "substring",
        "sum",
        "total",
        "trim",
        "typeof",
        "unicode",
        "upper",
    ];
    ALLOWED
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

/// Apply a deny-by-default decision to one event. `first` and `second` are
/// SQLite's first and second action arguments; `database` is the database name.
/// The policy intentionally denies user PRAGMAs and all transaction commands.
pub fn action(
    action: i32,
    first: Option<&str>,
    second: Option<&str>,
    database: Option<&str>,
) -> Decision {
    let allowed = match action {
        ffi::SQLITE_SELECT | ffi::SQLITE_RECURSIVE => true,
        ffi::SQLITE_READ => match (first, database) {
            (Some(table), Some(db)) => {
                db.eq_ignore_ascii_case("main")
                    && !table
                        .as_bytes()
                        .get(..7)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"sqlite_"))
            }
            _ => false,
        },
        ffi::SQLITE_FUNCTION => second.is_some_and(allowed_function),
        _ => false,
    };
    if allowed {
        Decision::Allow
    } else {
        Decision::Deny
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_events_and_known_deterministic_functions_only() {
        assert_eq!(
            action(ffi::SQLITE_SELECT, None, None, None),
            Decision::Allow
        );
        assert_eq!(
            action(ffi::SQLITE_READ, Some("pages"), Some("title"), Some("main")),
            Decision::Allow
        );
        assert_eq!(
            action(ffi::SQLITE_FUNCTION, None, Some("LOWER"), None),
            Decision::Allow
        );
        for name in [
            "random",
            "datetime",
            "load_extension",
            "readfile",
            "unknown",
        ] {
            assert_eq!(
                action(ffi::SQLITE_FUNCTION, None, Some(name), None),
                Decision::Deny
            );
        }
        for code in [
            ffi::SQLITE_INSERT,
            ffi::SQLITE_UPDATE,
            ffi::SQLITE_DELETE,
            ffi::SQLITE_PRAGMA,
            ffi::SQLITE_TRANSACTION,
            ffi::SQLITE_ATTACH,
            ffi::SQLITE_DETACH,
            -1,
        ] {
            assert_eq!(action(code, None, None, None), Decision::Deny);
        }
        assert_eq!(
            action(
                ffi::SQLITE_READ,
                Some("sqlite_schema"),
                Some("sql"),
                Some("main")
            ),
            Decision::Deny
        );
        assert_eq!(
            action(ffi::SQLITE_READ, Some("pages"), Some("title"), Some("temp")),
            Decision::Deny
        );
        assert_eq!(action(ffi::SQLITE_READ, None, None, None), Decision::Deny);
        assert_eq!(
            action(ffi::SQLITE_FUNCTION, None, None, None),
            Decision::Deny
        );
    }
}
