//! Conservative, unwired SQLite semantic admission foundation.
//!
//! Its sole production constructor consumes a trusted catalog token issued
//! only after FULL integrity_check of the revalidated immutable worker image.
//! Introspection records actual table kinds, column nullability and collations,
//! hidden/generated columns and complete non-partial/non-expression unique keys.
//! Caller-supplied declarations and deserialization must never supply facts.
//! This analysis never replaces SQLite prepare-tail, readonly, authorizer,
//! resource or OS-boundary checks and never grants a worker readiness token.

#[cfg(target_os = "macos")]
mod catalog;
#[cfg(target_os = "macos")]
pub(crate) use catalog::verified_schema;

use sqlparser::ast::{
    BinaryOperator, Expr, GroupByExpr, LimitClause, ObjectNamePart, OrderByKind, Query,
    SelectFlavor, SelectItem, SetExpr, Statement, TableFactor,
};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

/// Both content and owned-file identity are retained for later revalidation.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SnapshotBinding {
    source_digest: [u8; 32],
    snapshot_digest: [u8; 32],
    device: u64,
    inode: u64,
}

#[derive(Clone, Debug)]
struct Column {
    name: String,
    non_null: bool,
    /// Ordinary stored column, not hidden or generated.
    plain: bool,
    /// Introspection verified the column's implicit comparison collation.
    binary_collation: bool,
}

#[derive(Clone, Debug)]
struct UniqueKey {
    columns: Vec<String>,
    /// True only for a complete, non-partial, non-expression unique key whose
    /// every index term has the built-in BINARY collation.
    complete_binary: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TableKind {
    Ordinary,
    View,
    Virtual,
    Shadow,
}

#[derive(Clone, Debug)]
struct Table {
    name: String,
    kind: TableKind,
    columns: Vec<Column>,
    unique_keys: Vec<UniqueKey>,
}

/// Opaque and non-deserializable. Only the nested trusted catalog reader can
/// construct production facts, from an integrity-checked worker connection.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedSchema {
    binding: SnapshotBinding,
    tables: Vec<Table>,
}

#[cfg(target_os = "macos")]
impl VerifiedSchema {
    pub(super) fn matches_image(&self, image: &super::snapshot::ImageStamp) -> bool {
        self.binding.source_digest == image.digest
            && self.binding.snapshot_digest == image.digest
            && self.binding.device == image.device
            && self.binding.inode == image.inode
    }
}

/// Preliminary facts are bound to exact SQL bytes and one owned snapshot.
#[derive(Clone, Debug)]
pub(crate) struct AdmissionFacts {
    binding: SnapshotBinding,
    sql: String,
    ordered: bool,
    total_order: bool,
    table_name: String,
    /// Canonical LIMIT/OFFSET text, or None. `stable` is false when a value
    /// uses an anonymous or named placeholder, whose bound index depends on
    /// the rest of the statement.
    limit: Option<LimitKey>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LimitKey {
    text: String,
    stable: bool,
}

impl AdmissionFacts {
    /// A variant must keep the original's row bound exactly: an added, removed
    /// or changed LIMIT/OFFSET can agree on one template and differ on others.
    pub(crate) fn same_limit_as(&self, original: &AdmissionFacts) -> bool {
        match (&self.limit, &original.limit) {
            (None, None) => true,
            (Some(mine), Some(theirs)) => {
                mine == theirs && (mine.stable || self.sql.as_bytes() == original.sql.as_bytes())
            }
            _ => false,
        }
    }
    /// Compare stored records only; the caller must independently revalidate the
    /// actual owned snapshot against this schema immediately before preparation.
    pub(crate) fn matches(&self, sql: &str, schema: &VerifiedSchema) -> bool {
        self.sql.as_bytes() == sql.as_bytes() && self.binding == schema.binding
    }
    pub(crate) fn table_name(&self) -> &str {
        &self.table_name
    }
    pub(crate) fn ordered(&self) -> bool {
        self.ordered
    }
    pub(crate) fn total_order(&self) -> bool {
        self.total_order
    }
}

fn equal(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}
fn magic_identifier(name: &str) -> bool {
    ["current_time", "current_date", "current_timestamp"]
        .iter()
        .any(|item| equal(name, item))
}

fn table<'a>(schema: &'a VerifiedSchema, name: &str) -> Result<&'a Table, &'static str> {
    let mut matching = schema.tables.iter().filter(|t| equal(&t.name, name));
    let found = matching
        .next()
        .ok_or("table is absent from verified snapshot schema")?;
    if matching.next().is_some() {
        return Err("ambiguous verified table name");
    }
    if found.kind != TableKind::Ordinary {
        return Err("views, virtual tables and shadow tables are not admitted");
    }
    Ok(found)
}

fn column<'a>(table: &'a Table, name: &str) -> Result<&'a Column, &'static str> {
    if magic_identifier(name) {
        return Err("ambiguous SQLite keyword identifier");
    }
    let mut matching = table.columns.iter().filter(|c| equal(&c.name, name));
    let found = matching
        .next()
        .ok_or("column is absent from verified table schema")?;
    if matching.next().is_some() {
        return Err("ambiguous verified column name");
    }
    if !found.plain {
        return Err("hidden or generated columns are not admitted");
    }
    if !found.binary_collation {
        return Err("column collation is not verified BINARY");
    }
    Ok(found)
}

/// Resolve only unqualified columns: no output aliases or name guessing.
fn column_expr<'a>(expr: &Expr, table: &'a Table) -> Result<&'a Column, &'static str> {
    match expr {
        Expr::Identifier(id) => column(table, &id.value),
        _ => Err("only unqualified column identifiers are admitted"),
    }
}

fn safe_filter(expr: &Expr, table: &Table) -> Result<(), &'static str> {
    let mut pending = vec![expr];
    let mut seen = 0usize;
    while let Some(expr) = pending.pop() {
        seen += 1;
        if seen > 512 {
            return Err("SQLite expression exceeds admission complexity limit");
        }
        match expr {
            Expr::Identifier(_) => {
                column_expr(expr, table)?;
            }
            Expr::Value(_) => (),
            Expr::Nested(inner) | Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
                pending.push(inner)
            }
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide
                    | BinaryOperator::Modulo
                    | BinaryOperator::StringConcat,
                right,
            } => {
                pending.push(left);
                pending.push(right);
            }
            _ => return Err("unsupported or nondeterministic expression"),
        }
    }
    Ok(())
}

// Conservative lexical complexity ceiling before constructing a parser AST.
// Quoted text and comments may be over-counted, which only narrows admission.
fn bounded_syntax(sql: &str) -> Result<(), &'static str> {
    let mut tokens = 0usize;
    let mut word = false;
    for ch in sql.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || !ch.is_ascii() {
            if !word {
                tokens += 1;
            }
            word = true;
        } else {
            word = false;
            if !ch.is_ascii_whitespace() {
                tokens += 1;
            }
        }
        if tokens > 512 {
            return Err("SQLite statement exceeds admission complexity limit");
        }
    }
    Ok(())
}

fn simple_limit(query: &Query) -> Result<bool, &'static str> {
    if query.fetch.is_some() {
        return Err("FETCH is unsupported");
    }
    let Some(limit) = &query.limit_clause else {
        return Ok(false);
    };
    match limit {
        LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        } => {
            if !limit_by.is_empty()
                || limit.as_ref().is_some_and(|v| !matches!(v, Expr::Value(_)))
                || offset
                    .as_ref()
                    .is_some_and(|v| !matches!(&v.value, Expr::Value(_)))
            {
                return Err("unsupported LIMIT or OFFSET expression");
            }
            if limit.is_none() && offset.is_none() {
                return Err("unsupported LIMIT");
            }
        }
        LimitClause::OffsetCommaLimit { offset, limit } => {
            if !matches!(offset, Expr::Value(_)) || !matches!(limit, Expr::Value(_)) {
                return Err("unsupported LIMIT or OFFSET expression");
            }
        }
    }
    Ok(true)
}

/// Analyze a deliberately narrow single-ordinary-table SELECT. CTEs, views,
/// joins, subqueries, functions, expressions in projections and all other
/// unverified forms fail closed. Expanding the subset needs separate proofs.
pub(crate) fn analyze(sql: &str, schema: &VerifiedSchema) -> Result<AdmissionFacts, &'static str> {
    if sql.len() > super::resources::MAX_SQL_BYTES as usize {
        return Err("SQLite statement exceeds syntax limit");
    }
    bounded_syntax(sql)?;
    let statements = std::panic::catch_unwind(|| Parser::parse_sql(&SQLiteDialect {}, sql))
        .map_err(|_| "invalid SQLite syntax")?
        .map_err(|_| "invalid SQLite syntax")?;
    let query = match statements.as_slice() {
        [Statement::Query(query)] => query,
        _ => return Err("expected exactly one SQLite SELECT"),
    };
    if query.with.is_some() {
        return Err("CTEs require separately verified scope admission");
    }
    if !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
    {
        return Err("unsupported SQLite query clause");
    }
    let select = match query.body.as_ref() {
        SetExpr::Select(select) => select,
        _ => return Err("compound, nested or non-SELECT query is unsupported"),
    };
    if !matches!(&select.flavor, SelectFlavor::Standard)
        || select.distinct.is_some()
        || select.top.is_some()
        || select.exclude.is_some()
        || select.into.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || !matches!(&select.group_by, GroupByExpr::Expressions(exprs, modifiers) if exprs.is_empty() && modifiers.is_empty())
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.having.is_some()
        || !select.named_window.is_empty()
        || select.qualify.is_some()
        || select.value_table_mode.is_some()
        || select.connect_by.is_some()
    {
        return Err("unsupported SELECT feature or aggregation");
    }
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return Err("a single non-joined table is required");
    }
    let name = match &select.from[0].relation {
        TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_hints,
        } if alias.is_none()
            && args.is_none()
            && with_hints.is_empty()
            && version.is_none()
            && !*with_ordinality
            && partitions.is_empty()
            && json_path.is_none()
            && sample.is_none()
            && index_hints.is_empty() =>
        {
            &name.0
        }
        _ => return Err("unsupported table source or alias"),
    };
    let table_name = match name.as_slice() {
        [ObjectNamePart::Identifier(name)] => &name.value,
        [
            ObjectNamePart::Identifier(db),
            ObjectNamePart::Identifier(name),
        ] if equal(&db.value, "main") => &name.value,
        _ => return Err("only main-schema ordinary tables are admitted"),
    };
    if table_name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err("SQLite internal tables are not admitted");
    }
    let table = table(schema, table_name)?;
    if select.projection.is_empty() {
        return Err("projection must name verified columns");
    }
    let mut projection = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let SelectItem::UnnamedExpr(expr) = item else {
            return Err("projection aliases and wildcards are unsupported");
        };
        projection.push(column_expr(expr, table)?);
    }
    if let Some(filter) = &select.selection {
        safe_filter(filter, table)?;
    }
    let limited = simple_limit(query)?;
    let mut order_columns = Vec::new();
    if let Some(order) = &query.order_by {
        if order.interpolate.is_some() {
            return Err("unsupported ORDER BY modifier");
        }
        let OrderByKind::Expressions(items) = &order.kind else {
            return Err("unsupported ORDER BY");
        };
        if items.is_empty() {
            return Err("empty ORDER BY");
        }
        for item in items {
            if item.with_fill.is_some() || item.options.nulls_first.is_some() {
                return Err("unsupported ORDER BY modifier");
            }
            order_columns.push(column_expr(&item.expr, table)?);
        }
    }
    let ordered = query.order_by.is_some();
    // A complete non-null unique key in the output and ORDER BY proves every
    // result row has a unique position. No aggregate/join/alias can duplicate it.
    let total_order = ordered
        && table.unique_keys.iter().any(|key| {
            key.complete_binary
                && !key.columns.is_empty()
                && key.columns.iter().all(|name| {
                    let Ok(col) = column(table, name) else {
                        return false;
                    };
                    col.non_null
                        && projection.iter().any(|p| equal(&p.name, name))
                        && order_columns.iter().any(|o| equal(&o.name, name))
                })
        });
    if limited && !total_order {
        return Err("LIMIT/OFFSET requires a proved total outer order");
    }
    // Conservatively avoid making any unproved ordered comparison, even without
    // a LIMIT: tied ordering requires a separate reviewed comparator contract.
    if ordered && !total_order {
        return Err("ORDER BY ties are not proven absent");
    }
    Ok(AdmissionFacts {
        binding: schema.binding.clone(),
        sql: sql.to_owned(),
        ordered,
        total_order,
        table_name: table.name.clone(),
        limit: query.limit_clause.as_ref().map(limit_key),
    })
}

/// Numeric literals and `?NNN` placeholders bind identically wherever they
/// appear; `?` and named placeholders take an index from their position.
fn limit_key(clause: &LimitClause) -> LimitKey {
    let values: Vec<&Expr> = match clause {
        LimitClause::LimitOffset { limit, offset, .. } => limit
            .iter()
            .chain(offset.as_ref().map(|offset| &offset.value))
            .collect(),
        LimitClause::OffsetCommaLimit { offset, limit } => vec![offset, limit],
    };
    let stable = values.iter().all(|value| match value {
        Expr::Value(value) => match &value.value {
            sqlparser::ast::Value::Number(..) => true,
            sqlparser::ast::Value::Placeholder(name) => {
                name.len() > 1
                    && name.starts_with('?')
                    && name[1..].bytes().all(|byte| byte.is_ascii_digit())
            }
            _ => false,
        },
        _ => false,
    });
    LimitKey {
        text: clause.to_string(),
        stable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test-only metadata is deliberately not a production provenance path.
    fn schema() -> VerifiedSchema {
        VerifiedSchema {
            binding: SnapshotBinding {
                source_digest: [1; 32],
                snapshot_digest: [2; 32],
                device: 3,
                inode: 4,
            },
            tables: vec![Table {
                name: "pages".into(),
                kind: TableKind::Ordinary,
                columns: vec![
                    Column {
                        name: "id".into(),
                        non_null: true,
                        plain: true,
                        binary_collation: true,
                    },
                    Column {
                        name: "title".into(),
                        non_null: false,
                        plain: true,
                        binary_collation: true,
                    },
                ],
                unique_keys: vec![UniqueKey {
                    columns: vec!["id".into()],
                    complete_binary: true,
                }],
            }],
        }
    }

    #[test]
    fn a_variant_keeps_the_original_row_bound_exactly() {
        let schema = schema();
        let facts = |sql| analyze(sql, &schema).unwrap();
        let unbounded = facts("SELECT id FROM pages WHERE id > ? ORDER BY id");
        let bounded = facts("SELECT id FROM pages WHERE id > ? ORDER BY id LIMIT 1000");
        let rewritten = facts("SELECT id FROM pages WHERE id + 0 > ? ORDER BY id LIMIT 1000");
        let offset = facts("SELECT id FROM pages WHERE id > ? ORDER BY id LIMIT 1000 OFFSET 1");
        // Adding, removing or changing a bound can agree on one template only.
        assert!(!bounded.same_limit_as(&unbounded));
        assert!(!unbounded.same_limit_as(&bounded));
        assert!(!offset.same_limit_as(&bounded));
        assert!(rewritten.same_limit_as(&bounded));
        assert!(unbounded.same_limit_as(&unbounded));
        // Numbered placeholders bind the same argument wherever they appear;
        // positional and named ones depend on the rest of the statement.
        let numbered = facts("SELECT id FROM pages WHERE id > ?1 ORDER BY id LIMIT ?2");
        let numbered_rewrite = facts("SELECT id FROM pages WHERE id + 0 > ?1 ORDER BY id LIMIT ?2");
        assert!(numbered_rewrite.same_limit_as(&numbered));
        let positional = facts("SELECT id FROM pages WHERE id > ? ORDER BY id LIMIT ?");
        let positional_rewrite = facts("SELECT id FROM pages WHERE id + 0 > ? ORDER BY id LIMIT ?");
        assert!(!positional_rewrite.same_limit_as(&positional));
        assert!(positional.same_limit_as(&positional));
        let named = facts("SELECT id FROM pages WHERE id > :low ORDER BY id LIMIT :count");
        let named_rewrite =
            facts("SELECT id FROM pages WHERE id + 0 > :low ORDER BY id LIMIT :count");
        assert!(!named_rewrite.same_limit_as(&named));
    }

    #[test]
    fn exact_sql_and_snapshot_identity_are_bound() {
        let schema = schema();
        let sql = "SELECT id, title FROM pages ORDER BY id LIMIT 3";
        let fact = analyze(sql, &schema).unwrap();
        assert!(fact.ordered() && fact.total_order());
        assert!(fact.matches(sql, &schema));
        assert!(!fact.matches("SELECT id, title FROM pages ORDER BY id LIMIT 4", &schema));
        assert!(!fact.matches("SELECT id, title FROM pages ORDER BY id LIMIT 3 ", &schema));
        let mut other = schema.clone();
        other.binding.inode += 1;
        assert!(!fact.matches(sql, &other));
        other = schema.clone();
        other.binding.snapshot_digest[0] ^= 1;
        assert!(!fact.matches(sql, &other));
        other = schema.clone();
        other.binding.source_digest[0] ^= 1;
        assert!(!fact.matches(sql, &other));
        other = schema.clone();
        other.binding.device += 1;
        assert!(!fact.matches(sql, &other));
    }

    #[test]
    fn unique_not_null_binary_key_is_required_for_any_ordered_comparison() {
        let sql = "SELECT id, title FROM pages ORDER BY id LIMIT 2";
        let schema = schema();
        assert!(analyze(sql, &schema).is_ok());
        assert!(analyze("SELECT ID, title FROM PAGES ORDER BY Id LIMIT 2", &schema).is_ok());
        assert!(analyze("SELECT id, title FROM pages WHERE id > 1", &schema).is_ok());
        assert!(analyze("SELECT title FROM pages ORDER BY id LIMIT 1", &schema).is_err());
        assert!(
            analyze(
                "SELECT id, title FROM pages ORDER BY title LIMIT 1",
                &schema
            )
            .is_err()
        );
        assert_eq!(
            analyze("SELECT id, title FROM pages LIMIT 1", &schema).unwrap_err(),
            "LIMIT/OFFSET requires a proved total outer order"
        );
        assert!(analyze("SELECT id, title FROM pages ORDER BY title", &schema).is_err());
        let mut nullable = schema.clone();
        nullable.tables[0].columns[0].non_null = false;
        assert!(analyze(sql, &nullable).is_err());
        let mut nonbinary = schema.clone();
        nonbinary.tables[0].columns[0].binary_collation = false;
        assert!(analyze(sql, &nonbinary).is_err());
        let mut generated = schema.clone();
        generated.tables[0].columns[0].plain = false;
        assert!(analyze(sql, &generated).is_err());
        let mut partial_or_expr = schema.clone();
        partial_or_expr.tables[0].unique_keys[0].complete_binary = false;
        assert!(analyze(sql, &partial_or_expr).is_err());
        let mut missing_key = schema.clone();
        missing_key.tables[0].unique_keys.clear();
        assert!(analyze(sql, &missing_key).is_err());
        assert!(
            analyze(
                "SELECT id FROM pages ORDER BY id COLLATE NOCASE LIMIT 2",
                &schema
            )
            .is_err()
        );
        assert!(analyze("SELECT id FROM pages ORDER BY id + 0 LIMIT 2", &schema).is_err());
    }

    #[test]
    fn composite_key_requires_every_projected_order_term() {
        let mut facts = schema();
        facts.tables[0].columns[1].non_null = true;
        facts.tables[0].unique_keys[0].columns = vec!["id".into(), "title".into()];
        assert!(
            analyze(
                "SELECT id, title FROM pages ORDER BY id, title LIMIT 3",
                &facts
            )
            .is_ok()
        );
        assert!(analyze("SELECT id, title FROM pages ORDER BY id LIMIT 3", &facts).is_err());
        assert!(analyze("SELECT id FROM pages ORDER BY id, title LIMIT 3", &facts).is_err());
        facts.tables[0].columns[1].non_null = false;
        assert!(
            analyze(
                "SELECT id, title FROM pages ORDER BY id, title LIMIT 3",
                &facts
            )
            .is_err()
        );
    }

    #[test]
    fn refuses_unverified_features_and_nondeterminism() {
        let schema = schema();
        for sql in [
            "SELECT random() FROM pages",
            "SELECT id FROM pages WHERE random() > 0",
            "SELECT id FROM pages WHERE id MATCH 'x'",
            "SELECT id FROM pages WHERE id IN (SELECT id FROM pages)",
            "SELECT id FROM pages JOIN pages p ON pages.id = p.id ORDER BY id LIMIT 1",
            "SELECT DISTINCT id FROM pages ORDER BY id LIMIT 1",
            "SELECT count(id) FROM pages ORDER BY id LIMIT 1",
            "WITH q AS (SELECT id FROM pages) SELECT id FROM q",
            "SELECT id FROM pages; DELETE FROM pages",
            "PRAGMA user_version",
            "SELECT id FROM pages ORDER BY id LIMIT random()",
        ] {
            assert!(analyze(sql, &schema).is_err(), "{sql}");
        }
        assert_eq!(
            analyze("WITH q AS (SELECT id FROM pages) SELECT id FROM q", &schema).unwrap_err(),
            "CTEs require separately verified scope admission"
        );
        for kind in [TableKind::View, TableKind::Virtual, TableKind::Shadow] {
            let mut unsafe_schema = schema.clone();
            unsafe_schema.tables[0].kind = kind;
            assert!(analyze("SELECT id FROM pages", &unsafe_schema).is_err());
        }
        let mut ambiguous = schema.clone();
        ambiguous.tables.push(ambiguous.tables[0].clone());
        assert!(analyze("SELECT id FROM pages", &ambiguous).is_err());
        assert!(
            analyze(
                &format!("SELECT id FROM pages WHERE {}", "id=1 OR ".repeat(300)),
                &schema
            )
            .is_err()
        );
    }
}
