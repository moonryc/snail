//! The sole production schema constructor consumes an opaque catalog token.
//! Its caller cannot substitute row descriptions, source declarations or DTOs.
use super::*;
use crate::sqlite::connection::Catalog;
use crate::sqlite::result::{Cell, ResultSet};

// Charge accumulated schema-fact allocations conservatively, including temporary key
// descriptions. This is independent of each native query's materialization cap.
struct FactBudget(usize);
impl FactBudget {
    fn charge(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.0 = self
            .0
            .checked_add(bytes)
            .filter(|total| *total <= crate::sqlite::resources::MAX_SCHEMA_FACT_BYTES)
            .ok_or("SQLite schema allocation limit exceeded")?;
        Ok(())
    }
    fn reserve<T>(&mut self, values: &mut Vec<T>, needed: usize) -> Result<(), &'static str> {
        if needed <= values.capacity() {
            return Ok(());
        }
        let bytes = (needed - values.capacity())
            .checked_mul(std::mem::size_of::<T>())
            .ok_or("SQLite schema allocation limit exceeded")?;
        self.charge(bytes)?;
        values
            .try_reserve_exact(needed - values.len())
            .map_err(|_| "SQLite schema allocation failed")?;
        self.charge(
            (values.capacity() - needed)
                .checked_mul(std::mem::size_of::<T>())
                .ok_or("SQLite schema allocation limit exceeded")?,
        )
    }
    fn copy(&mut self, value: &str) -> Result<String, &'static str> {
        self.charge(value.len())?;
        let mut result = String::new();
        result
            .try_reserve_exact(value.len())
            .map_err(|_| "SQLite schema allocation failed")?;
        self.charge(result.capacity() - value.len())?;
        result.push_str(value);
        Ok(result)
    }
}

fn text(value: &Cell) -> Result<&str, &'static str> {
    match value {
        Cell::Text(bytes) => std::str::from_utf8(bytes).map_err(|_| "invalid SQLite catalog text"),
        _ => Err("unexpected SQLite catalog storage class"),
    }
}
fn integer(value: &Cell) -> Result<i64, &'static str> {
    match value {
        Cell::Integer(value) => Ok(*value),
        _ => Err("unexpected SQLite catalog storage class"),
    }
}
fn flag(value: &Cell) -> Result<bool, &'static str> {
    match integer(value)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err("invalid SQLite catalog flag"),
    }
}
fn named<'a>(set: &ResultSet, row: &'a [Cell], name: &str) -> Result<&'a Cell, &'static str> {
    if row.len() != set.columns.len() {
        return Err("invalid SQLite catalog row width");
    }
    let mut matching = set
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.as_str() == name);
    let index = matching.next().ok_or("missing SQLite catalog column")?.0;
    if matching.next().is_some() {
        return Err("ambiguous SQLite catalog column");
    }
    Ok(&row[index])
}
fn name(value: &Cell, budget: &mut FactBudget) -> Result<String, &'static str> {
    let value = text(value)?;
    if value.is_empty()
        || value.contains('\0')
        || value.len() > super::super::resources::MAX_SQL_BYTES as usize
    {
        return Err("invalid SQLite catalog identifier");
    }
    budget.copy(value)
}

type PrimaryColumns = Vec<(i64, String, bool)>;

fn columns(
    catalog: &Catalog<'_, '_>,
    table: &str,
    expected: usize,
    budget: &mut FactBudget,
) -> Result<(Vec<Column>, PrimaryColumns), &'static str> {
    let rows = catalog.columns(table)?;
    if rows.rows.len() != expected || expected == 0 {
        return Err("SQLite column count differs from catalog");
    }
    let mut columns: Vec<Column> = Vec::new();
    let mut primary = Vec::new();
    budget.reserve(&mut columns, expected)?;
    budget.reserve(&mut primary, expected)?;
    for (position, row) in rows.rows.iter().enumerate() {
        catalog.check_time()?;
        if integer(named(&rows, row, "cid")?)? != position as i64 {
            return Err("invalid SQLite column ordinal");
        }
        let column_name = name(named(&rows, row, "name")?, budget)?;
        if columns
            .iter()
            .any(|column| equal(&column.name, &column_name))
        {
            return Err("ambiguous SQLite column name");
        }
        let declared = text(named(&rows, row, "type")?)?;
        let not_null = flag(named(&rows, row, "notnull")?)?;
        let hidden = integer(named(&rows, row, "hidden")?)?;
        if !(0..=3).contains(&hidden) {
            return Err("unknown SQLite column kind");
        }
        let pk = integer(named(&rows, row, "pk")?)?;
        if pk < 0 || pk > expected as i64 {
            return Err("invalid SQLite primary key ordinal");
        }
        let metadata = catalog.column_metadata(table, &column_name)?;
        if pk > 0 && !metadata.primary_key {
            return Err("inconsistent SQLite primary key metadata");
        }
        let integer_type = declared.eq_ignore_ascii_case("INTEGER")
            && metadata
                .declared_type
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("INTEGER"));
        if pk > 0 {
            primary.push((pk, budget.copy(&column_name)?, integer_type));
        }
        columns.push(Column {
            name: column_name,
            non_null: not_null && metadata.non_null,
            plain: hidden == 0,
            binary_collation: metadata.collation.eq_ignore_ascii_case("BINARY"),
        });
    }
    primary.sort_by_key(|item| item.0);
    if primary
        .iter()
        .enumerate()
        .any(|(index, item)| item.0 != index as i64 + 1)
    {
        return Err("incomplete SQLite primary key ordinals");
    }
    Ok((columns, primary))
}

fn unique_keys(
    catalog: &Catalog<'_, '_>,
    table: &str,
    columns: &[Column],
    primary: &[(i64, String, bool)],
    without_rowid: bool,
    budget: &mut FactBudget,
) -> Result<Vec<UniqueKey>, &'static str> {
    let indexes = catalog.indexes(table)?;
    let mut keys = Vec::new();
    let mut names: Vec<String> = Vec::new();
    budget.reserve(
        &mut keys,
        indexes
            .rows
            .len()
            .checked_add(1)
            .ok_or("SQLite schema allocation limit exceeded")?,
    )?;
    budget.reserve(&mut names, indexes.rows.len())?;
    let mut primary_index = false;
    for row in &indexes.rows {
        catalog.check_time()?;
        let index_name = name(named(&indexes, row, "name")?, budget)?;
        if names.iter().any(|name| equal(name, &index_name)) {
            return Err("ambiguous SQLite index name");
        }
        names.push(budget.copy(&index_name)?);
        let unique = flag(named(&indexes, row, "unique")?)?;
        let partial = flag(named(&indexes, row, "partial")?)?;
        let origin = text(named(&indexes, row, "origin")?)?;
        if !["c", "u", "pk"].contains(&origin) {
            return Err("unknown SQLite index origin");
        }
        if origin == "pk" {
            if !unique || partial {
                return Err("invalid SQLite primary key index");
            }
            primary_index = true;
        }
        if !unique || partial {
            continue;
        }
        let terms = catalog.index_terms(&index_name)?;
        let mut names = Vec::new();
        budget.reserve(&mut names, terms.rows.len())?;
        let mut complete_binary = true;
        let mut expected = 0;
        for row in &terms.rows {
            catalog.check_time()?;
            if !flag(named(&terms, row, "key")?)? {
                continue;
            }
            if integer(named(&terms, row, "seqno")?)? != expected {
                return Err("invalid SQLite index term ordinal");
            }
            expected += 1;
            flag(named(&terms, row, "desc")?)?;
            let cid = integer(named(&terms, row, "cid")?)?;
            if cid < 0 {
                complete_binary = false;
                continue;
            }
            let term = name(named(&terms, row, "name")?, budget)?;
            let collation = text(named(&terms, row, "coll")?)?;
            let column = columns
                .get(cid as usize)
                .ok_or("invalid SQLite index column ordinal")?;
            complete_binary &= equal(&column.name, &term)
                && column.plain
                && column.binary_collation
                && collation.eq_ignore_ascii_case("BINARY");
            names.push(term);
        }
        if names.is_empty() {
            complete_binary = false;
        }
        keys.push(UniqueKey {
            columns: names,
            complete_binary,
        });
    }
    // An INTEGER PRIMARY KEY with no backing primary index is a rowid alias.
    // Still require explicit verified NOT NULL; a bare PK flag is insufficient.
    if !without_rowid
        && !primary_index
        && let [(1, name, true)] = primary
    {
        let column = columns
            .iter()
            .find(|column| equal(&column.name, name))
            .ok_or("missing SQLite primary key column")?;
        if column.plain && column.non_null && column.binary_collation {
            let mut columns = Vec::new();
            budget.reserve(&mut columns, 1)?;
            columns.push(budget.copy(name)?);
            keys.push(UniqueKey {
                columns,
                complete_binary: true,
            });
        }
    }
    Ok(keys)
}

pub(crate) fn verified_schema(catalog: Catalog<'_, '_>) -> Result<VerifiedSchema, &'static str> {
    let rows = catalog.tables()?;
    let mut tables: Vec<Table> = Vec::new();
    let mut budget = FactBudget(0);
    budget.charge(std::mem::size_of::<VerifiedSchema>())?;
    budget.reserve(&mut tables, rows.rows.len())?;
    for row in &rows.rows {
        catalog.check_time()?;
        if text(named(&rows, row, "schema")?)? != "main" {
            return Err("unexpected SQLite catalog schema");
        }
        let name = name(named(&rows, row, "name")?, &mut budget)?;
        if name.to_ascii_lowercase().starts_with("sqlite_") {
            continue;
        }
        if tables.iter().any(|table| equal(&table.name, &name)) {
            return Err("ambiguous SQLite table name");
        }
        let kind = match text(named(&rows, row, "type")?)? {
            "table" => TableKind::Ordinary,
            "view" => TableKind::View,
            "virtual" => TableKind::Virtual,
            "shadow" => TableKind::Shadow,
            _ => return Err("unknown SQLite table kind"),
        };
        let without_rowid = flag(named(&rows, row, "wr")?)?;
        flag(named(&rows, row, "strict")?)?;
        let count = usize::try_from(integer(named(&rows, row, "ncol")?)?)
            .map_err(|_| "invalid SQLite column count")?;
        let (columns, unique_keys) = if kind == TableKind::Ordinary {
            let (columns, primary) = columns(&catalog, &name, count, &mut budget)?;
            let unique_keys = unique_keys(
                &catalog,
                &name,
                &columns,
                &primary,
                without_rowid,
                &mut budget,
            )?;
            (columns, unique_keys)
        } else {
            (Vec::new(), Vec::new())
        };
        tables.push(Table {
            name,
            kind,
            columns,
            unique_keys,
        });
    }
    let stamp = catalog.stamp()?;
    Ok(VerifiedSchema {
        binding: SnapshotBinding {
            source_digest: stamp.digest,
            snapshot_digest: stamp.digest,
            device: stamp.device,
            inode: stamp.inode,
        },
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aggregate_schema_budget_checks_overflow_and_reserves_before_copy() {
        let maximum = crate::sqlite::resources::MAX_SCHEMA_FACT_BYTES;
        let mut budget = FactBudget(maximum - 1);
        assert!(budget.charge(1).is_ok());
        assert!(budget.charge(1).is_err());
        assert!(FactBudget(usize::MAX).charge(1).is_err());
        let mut empty: Vec<String> = Vec::new();
        assert!(FactBudget(maximum).reserve(&mut empty, 1).is_err());
        assert_eq!(empty.capacity(), 0);
        assert!(FactBudget(maximum).copy("x").is_err());
        let mut budget = FactBudget(0);
        assert_eq!(budget.copy("a\0b").unwrap(), "a\0b");
        assert_eq!(budget.0, 3);
    }

    #[test]
    fn catalog_scalars_do_not_coerce_storage_classes_or_flags() {
        assert_eq!(integer(&Cell::Integer(i64::MIN)).unwrap(), i64::MIN);
        assert!(integer(&Cell::Real(1.0)).is_err());
        assert!(text(&Cell::Blob(b"table".to_vec())).is_err());
        assert!(flag(&Cell::Integer(2)).is_err());
        assert!(flag(&Cell::Integer(-1)).is_err());
    }
    #[test]
    fn catalog_column_lookup_rejects_duplicate_names_and_partial_rows() {
        let set = ResultSet {
            columns: vec!["name".into(), "name".into()],
            rows: vec![],
        };
        assert!(named(&set, &[Cell::Null, Cell::Null], "name").is_err());
        assert!(named(&set, &[Cell::Null], "name").is_err());
    }
}
