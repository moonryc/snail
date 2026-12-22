//! Private, deadline-bound catalog access. The token is issued only after FULL
//! integrity_check succeeds on the connection's revalidated immutable image.
use super::*;
use crate::sqlite::result::{Cell as Value, ResultSet};
use crate::sqlite::snapshot::ImageStamp;
use std::ffi::CString;

const CATALOG_ROWS: usize = 4096;
const CATALOG_COLUMNS: usize = 8;

pub(crate) struct Catalog<'connection, 'ready> {
    connection: &'connection Connection<'ready>,
    _scope: AuthorizationScope<'connection>,
    deadline: DeadlineGuard<'connection, 'ready>,
    stamp: ImageStamp,
}

pub(crate) struct ColumnMetadata {
    pub declared_type: Option<String>,
    pub collation: String,
    pub non_null: bool,
    pub primary_key: bool,
}

fn integrity_success(rows: &ResultSet) -> bool {
    matches!(rows.rows.as_slice(), [row] if matches!(row.as_slice(), [Value::Text(text)] if text == b"ok"))
        && rows.columns.len() == 1
}

fn quoted_name(name: &str) -> Result<String, &'static str> {
    if name.is_empty() || name.len() > resources::MAX_SQL_BYTES as usize || name.contains('\0') {
        return Err("invalid SQLite catalog name");
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

impl<'ready> Connection<'ready> {
    pub(crate) fn catalog(&self) -> Result<Catalog<'_, 'ready>, &'static str> {
        let stamp = self._ready.snapshot().revalidated_stamp()?;
        let scope = self.authorization.enter(authorization::Scope::Catalog)?;
        let deadline = self.deadline(resources::STATEMENT_TIMEOUT_MS)?;
        let catalog = Catalog {
            connection: self,
            _scope: scope,
            deadline,
            stamp,
        };
        let result = catalog.read(c"PRAGMA main.integrity_check", 1)?;
        if !integrity_success(&result) {
            return Err("SQLite full integrity_check did not succeed");
        }
        if self._ready.snapshot().revalidated_stamp()? != catalog.stamp
            || catalog.deadline.expired()
        {
            return Err("SQLite catalog image changed or deadline expired");
        }
        Ok(catalog)
    }
}

#[cfg(test)]
use super::statement::AllocationBudget;

impl Catalog<'_, '_> {
    pub(crate) fn check_time(&self) -> Result<(), &'static str> {
        if self.deadline.expired() {
            Err("SQLite catalog deadline exceeded")
        } else {
            Ok(())
        }
    }
    fn read(&self, sql: &CStr, row_limit: usize) -> Result<ResultSet, &'static str> {
        self.check_time()?;
        let mut statement = self.connection.prepare_native(sql)?;
        let result = statement.materialize(&self.deadline, row_limit, CATALOG_COLUMNS)?;
        statement.finish()?;
        Ok(result)
    }

    fn named(&self, pragma: &str, name: &str) -> Result<ResultSet, &'static str> {
        let sql = CString::new(format!("PRAGMA main.{pragma}({})", quoted_name(name)?))
            .map_err(|_| "invalid SQLite catalog name")?;
        self.read(&sql, CATALOG_ROWS)
    }
    /// Fixed-template layout facts, never a user PRAGMA or setter. The caller
    /// must retain the ordinary catalog/image revalidation before publishing.
    pub(crate) fn page_layout(&self) -> Result<(u64, u64, u64), &'static str> {
        let scalar = |sql| -> Result<u64, &'static str> {
            let set = self.read(sql, 1)?;
            match set.rows.as_slice() {
                [row] if set.columns.len() == 1 => match row.as_slice() {
                    [Value::Integer(value)] if *value > 0 => Ok(*value as u64),
                    _ => Err("invalid SQLite page-layout value"),
                },
                _ => Err("invalid SQLite page-layout shape"),
            }
        };
        let page_size = scalar(c"PRAGMA main.page_size")?;
        let page_count = scalar(c"PRAGMA main.page_count")?;
        let logical_bytes = page_size
            .checked_mul(page_count)
            .filter(|bytes| *bytes <= self.stamp.bytes)
            .ok_or("SQLite logical size exceeds its verified image")?;
        if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err("invalid SQLite page size");
        }
        self.check_time()?;
        Ok((page_size, page_count, logical_bytes))
    }
    pub(crate) fn tables(&self) -> Result<ResultSet, &'static str> {
        self.read(c"PRAGMA main.table_list", CATALOG_ROWS)
    }
    pub(crate) fn columns(&self, name: &str) -> Result<ResultSet, &'static str> {
        self.named("table_xinfo", name)
    }
    pub(crate) fn indexes(&self, name: &str) -> Result<ResultSet, &'static str> {
        self.named("index_list", name)
    }
    pub(crate) fn index_terms(&self, name: &str) -> Result<ResultSet, &'static str> {
        self.named("index_xinfo", name)
    }
    pub(crate) fn stamp(&self) -> Result<ImageStamp, &'static str> {
        if self.connection._ready.snapshot().revalidated_stamp()? != self.stamp
            || self.deadline.expired()
        {
            return Err("SQLite catalog image changed or deadline expired");
        }
        Ok(self.stamp.clone())
    }
    pub(crate) fn column_metadata(
        &self,
        table: &str,
        column: &str,
    ) -> Result<ColumnMetadata, &'static str> {
        quoted_name(table)?;
        quoted_name(column)?;
        if self.deadline.expired() {
            return Err("SQLite catalog deadline exceeded");
        }
        let table = CString::new(table).map_err(|_| "invalid SQLite catalog name")?;
        let column = CString::new(column).map_err(|_| "invalid SQLite catalog name")?;
        let (mut declared, mut collation) = (ptr::null(), ptr::null());
        let (mut non_null, mut primary_key, mut increment) = (-1, -1, -1);
        if unsafe {
            ffi::sqlite3_table_column_metadata(
                self.connection.db,
                c"main".as_ptr(),
                table.as_ptr(),
                column.as_ptr(),
                &mut declared,
                &mut collation,
                &mut non_null,
                &mut primary_key,
                &mut increment,
            )
        } != ffi::SQLITE_OK
            || collation.is_null()
            || ![0, 1].contains(&non_null)
            || ![0, 1].contains(&primary_key)
            || ![0, 1].contains(&increment)
            || self.deadline.expired()
        {
            return Err("cannot inspect SQLite column metadata");
        }
        fn text(pointer: *const c_char) -> Result<String, &'static str> {
            let bytes = unsafe { CStr::from_ptr(pointer) }.to_bytes();
            if bytes.len() > 1024 {
                return Err("SQLite column metadata exceeds limit");
            }
            std::str::from_utf8(bytes)
                .map(str::to_owned)
                .map_err(|_| "invalid SQLite column metadata")
        }
        Ok(ColumnMetadata {
            declared_type: if declared.is_null() {
                None
            } else {
                Some(text(declared)?)
            },
            collation: text(collation)?,
            non_null: non_null == 1,
            primary_key: primary_key == 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn integrity_success_requires_one_exact_typed_success_row() {
        let make = |rows| ResultSet {
            columns: vec!["integrity_check".into()],
            rows,
        };
        assert!(integrity_success(&make(vec![vec![Value::Text(
            b"ok".to_vec()
        )]])));
        for rows in [
            vec![],
            vec![vec![Value::Blob(b"ok".to_vec())]],
            vec![vec![Value::Text(b"OK".to_vec())]],
            vec![
                vec![Value::Text(b"ok".to_vec())],
                vec![Value::Text(b"ok".to_vec())],
            ],
        ] {
            assert!(!integrity_success(&make(rows)));
        }
    }
    #[test]
    fn catalog_name_quoting_is_exact_and_bounded() {
        assert_eq!(quoted_name("a\"b").unwrap(), "\"a\"\"b\"");
        assert!(quoted_name("").is_err());
        assert!(quoted_name("a\0b").is_err());
    }
    #[test]
    fn catalog_budget_counts_container_storage_before_payloads() {
        let mut budget =
            AllocationBudget(resources::MAX_RESULT_BYTES - std::mem::size_of::<Value>());
        budget.charge(std::mem::size_of::<Value>()).unwrap();
        assert!(budget.copy(b"x").is_err());
        assert!(AllocationBudget(usize::MAX).charge(1).is_err());
    }
}
