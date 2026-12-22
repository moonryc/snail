//! Conservative, unwired SQLite semantic admission foundation.
//!
//! This module cannot construct production schema facts yet. A future trusted
//! introspector must build them from the same revalidated owned immutable
//! snapshot, including source/copy identity, table kinds, column nullability
//! and collations, and complete non-partial/non-expression unique indexes.
//! Caller-supplied declarations and deserialization must never supply facts.
//! This analysis never replaces SQLite prepare-tail, readonly, authorizer,
//! resource or OS-boundary checks and never grants a worker readiness token.

use sqlparser::ast::{BinaryOperator, Expr, GroupByExpr, LimitClause, ObjectNamePart, OrderByKind, Query, SelectFlavor, SelectItem, SetExpr, Statement, TableFactor};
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
enum TableKind { Ordinary, View, Virtual }

#[derive(Clone, Debug)]
struct Table {
    name: String,
    kind: TableKind,
    columns: Vec<Column>,
    unique_keys: Vec<UniqueKey>,
}

/// Opaque and non-deserializable. There is deliberately no production
/// constructor until a snapshot-bound trusted schema introspector exists.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedSchema {
    binding: SnapshotBinding,
    tables: Vec<Table>,
}

/// Preliminary facts are bound to exact SQL bytes and one owned snapshot.
#[derive(Clone, Debug)]
pub(crate) struct AdmissionFacts {
    binding: SnapshotBinding,
    sql: String,
    ordered: bool,
    total_order: bool,
}

impl AdmissionFacts {
    pub(crate) fn matches(&self, sql: &str, schema: &VerifiedSchema) -> bool {
        self.sql.as_bytes() == sql.as_bytes() && self.binding == schema.binding
    }
    pub(crate) fn ordered(&self) -> bool { self.ordered }
    pub(crate) fn total_order(&self) -> bool { self.total_order }
}

fn equal(a: &str, b: &str) -> bool { a.eq_ignore_ascii_case(b) }
fn magic_identifier(name: &str) -> bool {
    ["current_time", "current_date", "current_timestamp"].iter().any(|item| equal(name, item))
}

fn table<'a>(schema: &'a VerifiedSchema, name: &str) -> Result<&'a Table, &'static str> {
    let mut matching = schema.tables.iter().filter(|t| equal(&t.name, name));
    let found = matching.next().ok_or("table is absent from verified snapshot schema")?;
    if matching.next().is_some() { return Err("ambiguous verified table name"); }
    if found.kind != TableKind::Ordinary { return Err("views and virtual tables are not admitted"); }
    Ok(found)
}

fn column<'a>(table: &'a Table, name: &str) -> Result<&'a Column, &'static str> {
    if magic_identifier(name) { return Err("ambiguous SQLite keyword identifier"); }
    let mut matching = table.columns.iter().filter(|c| equal(&c.name, name));
    let found = matching.next().ok_or("column is absent from verified table schema")?;
    if matching.next().is_some() { return Err("ambiguous verified column name"); }
    if !found.binary_collation { return Err("column collation is not verified BINARY"); }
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
    match expr {
        Expr::Identifier(_) => { column_expr(expr, table)?; Ok(()) }
        Expr::Value(_) => Ok(()),
        Expr::Nested(inner) | Expr::IsNull(inner) | Expr::IsNotNull(inner) => safe_filter(inner, table),
        Expr::BinaryOp { left, op, right } if matches!(op,
            BinaryOperator::Eq | BinaryOperator::NotEq | BinaryOperator::Gt | BinaryOperator::GtEq |
            BinaryOperator::Lt | BinaryOperator::LtEq | BinaryOperator::And | BinaryOperator::Or |
            BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply |
            BinaryOperator::Divide | BinaryOperator::Modulo | BinaryOperator::StringConcat
        ) => { safe_filter(left, table)?; safe_filter(right, table) }
        _ => Err("unsupported or nondeterministic expression"),
    }
}

fn simple_limit(query: &Query) -> Result<bool, &'static str> {
    if query.fetch.is_some() { return Err("FETCH is unsupported"); }
    let Some(limit) = &query.limit_clause else { return Ok(false); };
    match limit {
        LimitClause::LimitOffset { limit, offset, limit_by } => {
            if !limit_by.is_empty() || limit.as_ref().is_some_and(|v| !matches!(v, Expr::Value(_)))
                || offset.as_ref().is_some_and(|v| !matches!(v.value, Expr::Value(_)))
            { return Err("unsupported LIMIT or OFFSET expression"); }
            if limit.is_none() && offset.is_none() { return Err("unsupported LIMIT"); }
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
    if sql.len() > super::resources::MAX_SQL_BYTES as usize { return Err("SQLite statement exceeds syntax limit"); }
    let statements = std::panic::catch_unwind(|| Parser::parse_sql(&SQLiteDialect {}, sql))
        .map_err(|_| "invalid SQLite syntax")?.map_err(|_| "invalid SQLite syntax")?;
    let query = match statements.as_slice() {
        [Statement::Query(query)] => query,
        _ => return Err("expected exactly one SQLite SELECT"),
    };
    if query.with.is_some() { return Err("CTEs require separately verified scope admission"); }
    if !query.locks.is_empty() || query.for_clause.is_some() || query.settings.is_some()
        || query.format_clause.is_some() || !query.pipe_operators.is_empty()
    { return Err("unsupported SQLite query clause"); }
    let select = match query.body.as_ref() {
        SetExpr::Select(select) => select,
        _ => return Err("compound, nested or non-SELECT query is unsupported"),
    };
    if !matches!(select.flavor, SelectFlavor::Standard) || select.distinct.is_some() || select.top.is_some()
        || select.exclude.is_some() || select.into.is_some() || !select.lateral_views.is_empty()
        || select.prewhere.is_some() || !matches!(&select.group_by, GroupByExpr::Expressions(exprs, modifiers) if exprs.is_empty() && modifiers.is_empty())
        || !select.cluster_by.is_empty() || !select.distribute_by.is_empty() || !select.sort_by.is_empty()
        || select.having.is_some() || !select.named_window.is_empty() || select.qualify.is_some()
        || select.value_table_mode.is_some() || select.connect_by.is_some()
    { return Err("unsupported SELECT feature or aggregation"); }
    if select.from.len() != 1 || !select.from[0].joins.is_empty() { return Err("a single non-joined table is required"); }
    let name = match &select.from[0].relation {
        TableFactor::Table { name, alias, args, with_hints, version, with_ordinality, partitions, json_path, sample, index_hints }
            if alias.is_none() && args.is_none() && with_hints.is_empty() && version.is_none()
                && !with_ordinality && partitions.is_empty() && json_path.is_none() && sample.is_none() && index_hints.is_empty() => &name.0,
        _ => return Err("unsupported table source or alias"),
    };
    let table_name = match name.as_slice() {
        [ObjectNamePart::Identifier(name)] => &name.value,
        [ObjectNamePart::Identifier(db), ObjectNamePart::Identifier(name)] if equal(&db.value, "main") => &name.value,
        _ => return Err("only main-schema ordinary tables are admitted"),
    };
    if table_name.to_ascii_lowercase().starts_with("sqlite_") { return Err("SQLite internal tables are not admitted"); }
    let table = table(schema, table_name)?;
    if select.projection.is_empty() { return Err("projection must name verified columns"); }
    let mut projection = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let SelectItem::UnnamedExpr(expr) = item else { return Err("projection aliases and wildcards are unsupported"); };
        projection.push(column_expr(expr, table)?);
    }
    if let Some(filter) = &select.selection { safe_filter(filter, table)?; }
    let limited = simple_limit(query)?;
    let mut order_columns = Vec::new();
    if let Some(order) = &query.order_by {
        if order.interpolate.is_some() { return Err("unsupported ORDER BY modifier"); }
        let OrderByKind::Expressions(items) = &order.kind else { return Err("unsupported ORDER BY"); };
        if items.is_empty() { return Err("empty ORDER BY"); }
        for item in items {
            if item.with_fill.is_some() || item.options.nulls_first.is_some() { return Err("unsupported ORDER BY modifier"); }
            order_columns.push(column_expr(&item.expr, table)?);
        }
    }
    let ordered = query.order_by.is_some();
    // A complete non-null unique key in the output and ORDER BY proves every
    // result row has a unique position. No aggregate/join/alias can duplicate it.
    let total_order = ordered && table.unique_keys.iter().any(|key| {
        key.complete_binary && !key.columns.is_empty() && key.columns.iter().all(|name| {
            let Ok(col) = column(table, name) else { return false; };
            col.non_null && projection.iter().any(|p| equal(&p.name, name))
                && order_columns.iter().any(|o| equal(&o.name, name))
        })
    });
    if limited && !total_order { return Err("LIMIT/OFFSET requires a proved total outer order"); }
    // Conservatively avoid making any unproved ordered comparison, even without
    // a LIMIT: tied ordering requires a separate reviewed comparator contract.
    if ordered && !total_order { return Err("ORDER BY ties are not proven absent"); }
    Ok(AdmissionFacts { binding: schema.binding.clone(), sql: sql.to_owned(), ordered, total_order })
}
