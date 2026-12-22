//! Pure preliminary policy for SQLite authorizer events.
//!
//! This is not a complete admission decision. Before enabling execution, the
//! worker must also reject virtual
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

/// Private driver scopes never come from query text or a manifest.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Scope {
    Candidate,
    Catalog,
    Begin,
    Rollback,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) struct Event<'a> {
    pub action: i32,
    pub first: Option<&'a str>,
    pub second: Option<&'a str>,
    pub database: Option<&'a str>,
    pub view: Option<&'a str>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn scoped_action(scope: Scope, event: Event<'_>, ordinary_read: bool) -> Decision {
    let Event {
        action: code,
        first,
        second,
        database,
        view,
    } = event;
    if view.is_some() {
        return Decision::Deny;
    }
    let allowed = match scope {
        Scope::Candidate => {
            action(code, first, second, database) == Decision::Allow
                && code != ffi::SQLITE_RECURSIVE
                && (code != ffi::SQLITE_READ || ordinary_read)
        }
        Scope::Begin | Scope::Rollback => {
            let expected = if scope == Scope::Begin {
                "BEGIN"
            } else {
                "ROLLBACK"
            };
            code == ffi::SQLITE_TRANSACTION
                && second.is_none()
                && database.is_none()
                && first.is_some_and(|name| name.eq_ignore_ascii_case(expected))
        }
        Scope::Catalog => match code {
            ffi::SQLITE_SELECT => true,
            ffi::SQLITE_READ => {
                first.is_some() && database.is_some_and(|db| db.eq_ignore_ascii_case("main"))
            }
            ffi::SQLITE_FUNCTION => second.is_some_and(allowed_function),
            ffi::SQLITE_PRAGMA => {
                database.is_some_and(|db| db.eq_ignore_ascii_case("main"))
                    && first.is_some_and(|name| {
                        let named = ["table_xinfo", "index_list", "index_xinfo"]
                            .iter()
                            .any(|item| name.eq_ignore_ascii_case(item));
                        let bare = [
                            "table_list",
                            "integrity_check",
                            "page_count",
                            "page_size",
                            "freelist_count",
                            "schema_version",
                        ]
                        .iter()
                        .any(|item| name.eq_ignore_ascii_case(item));
                        (named && second.is_some_and(|value| !value.is_empty()))
                            || (bare && second.is_none())
                    })
            }
            _ => false,
        },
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
    fn event<'a>(
        code: i32,
        first: Option<&'a str>,
        second: Option<&'a str>,
        database: Option<&'a str>,
    ) -> Event<'a> {
        Event {
            action: code,
            first,
            second,
            database,
            view: None,
        }
    }

    #[test]
    fn catalog_read_scope_does_not_admit_candidate_schema_reads() {
        let catalog = event(
            ffi::SQLITE_READ,
            Some("sqlite_schema"),
            Some("sql"),
            Some("main"),
        );
        assert_eq!(
            scoped_action(Scope::Catalog, catalog, false),
            Decision::Allow
        );
        let candidate = event(
            ffi::SQLITE_READ,
            Some("sqlite_schema"),
            Some("sql"),
            Some("main"),
        );
        assert_eq!(
            scoped_action(Scope::Candidate, candidate, true),
            Decision::Deny
        );
        for verified in [false, true] {
            let read = event(ffi::SQLITE_READ, Some("records"), Some("id"), Some("main"));
            assert_eq!(
                scoped_action(Scope::Candidate, read, verified),
                if verified {
                    Decision::Allow
                } else {
                    Decision::Deny
                }
            );
        }
        let mut view = event(ffi::SQLITE_READ, Some("records"), Some("id"), Some("main"));
        view.view = Some("record_view");
        assert_eq!(scoped_action(Scope::Catalog, view, true), Decision::Deny);
    }

    #[test]
    fn catalog_pragmas_are_named_read_controls_not_candidate_permissions() {
        assert_eq!(
            scoped_action(
                Scope::Catalog,
                event(
                    ffi::SQLITE_PRAGMA,
                    Some("table_xinfo"),
                    Some("records"),
                    Some("main")
                ),
                false
            ),
            Decision::Allow
        );
        for (scope, name, argument, database) in [
            (
                Scope::Candidate,
                "table_xinfo",
                Some("records"),
                Some("main"),
            ),
            (Scope::Catalog, "page_size", Some("4096"), Some("main")),
            (Scope::Catalog, "integrity_check", None, Some("temp")),
            (Scope::Catalog, "writable_schema", None, Some("main")),
            (Scope::Catalog, "table_xinfo", None, Some("main")),
        ] {
            assert_eq!(
                scoped_action(
                    scope,
                    event(ffi::SQLITE_PRAGMA, Some(name), argument, database),
                    false
                ),
                Decision::Deny
            );
        }
        assert_eq!(
            scoped_action(
                Scope::Catalog,
                event(
                    ffi::SQLITE_PRAGMA,
                    Some("integrity_check"),
                    None,
                    Some("main")
                ),
                false
            ),
            Decision::Allow
        );
    }

    #[test]
    fn private_transaction_scope_is_exact_and_never_a_candidate_permission() {
        for (scope, command, expected) in [
            (Scope::Begin, "BEGIN", Decision::Allow),
            (Scope::Rollback, "ROLLBACK", Decision::Allow),
            (Scope::Begin, "ROLLBACK", Decision::Deny),
            (Scope::Rollback, "COMMIT", Decision::Deny),
            (Scope::Candidate, "BEGIN", Decision::Deny),
            (Scope::Candidate, "ROLLBACK", Decision::Deny),
        ] {
            assert_eq!(
                scoped_action(
                    scope,
                    event(ffi::SQLITE_TRANSACTION, Some(command), None, None),
                    false
                ),
                expected
            );
        }
        assert_eq!(
            scoped_action(
                Scope::Begin,
                event(ffi::SQLITE_SELECT, None, None, None),
                false
            ),
            Decision::Deny
        );
    }
}
