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

struct Statement(*mut ffi::sqlite3_stmt);
impl Statement {
    fn finish(mut self) -> Result<(), &'static str> {
        let raw = std::mem::replace(&mut self.0, ptr::null_mut());
        if unsafe { ffi::sqlite3_finalize(raw) } != ffi::SQLITE_OK {
            return Err("cannot finalize SQLite catalog statement");
        }
        Ok(())
    }
}
impl Drop for Statement {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ffi::sqlite3_finalize(self.0);
            }
        }
    }
}

struct AllocationBudget(usize);
impl AllocationBudget {
    fn charge(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.0 = self
            .0
            .checked_add(bytes)
            .filter(|total| *total <= resources::MAX_RESULT_BYTES)
            .ok_or("SQLite catalog allocation limit exceeded")?;
        Ok(())
    }
    fn copy(&mut self, bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
        self.charge(bytes.len())?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(bytes.len())
            .map_err(|_| "SQLite catalog allocation failed")?;
        result.extend_from_slice(bytes);
        Ok(result)
    }
}

impl Catalog<'_, '_> {
    pub(crate) fn check_time(&self) -> Result<(), &'static str> {
        if self.deadline.expired() {
            Err("SQLite catalog deadline exceeded")
        } else {
            Ok(())
        }
    }
    fn read(&self, sql: &CStr, row_limit: usize) -> Result<ResultSet, &'static str> {
        if self.deadline.expired() || sql.to_bytes().len() > resources::MAX_SQL_BYTES as usize {
            return Err("SQLite catalog deadline or SQL limit exceeded");
        }
        let mut statement = ptr::null_mut();
        let mut tail = ptr::null();
        let rc = unsafe {
            ffi::sqlite3_prepare_v3(
                self.connection.db,
                sql.as_ptr(),
                -1,
                0,
                &mut statement,
                &mut tail,
            )
        };
        let statement = Statement(statement);
        if rc != ffi::SQLITE_OK
            || statement.0.is_null()
            || tail.is_null()
            || unsafe { *tail } != 0
            || unsafe { ffi::sqlite3_stmt_readonly(statement.0) } != 1
        {
            return Err("cannot prepare read-only SQLite catalog statement");
        }
        let count = usize::try_from(unsafe { ffi::sqlite3_column_count(statement.0) })
            .ok()
            .filter(|count| (1..=CATALOG_COLUMNS).contains(count))
            .ok_or("invalid SQLite catalog column count")?;
        let mut budget = AllocationBudget(0);
        budget.charge(std::mem::size_of::<ResultSet>() + count * std::mem::size_of::<String>())?;
        let mut columns = Vec::with_capacity(count);
        for index in 0..count {
            let name = unsafe { ffi::sqlite3_column_name(statement.0, index as i32) };
            if name.is_null() {
                return Err("missing SQLite catalog column name");
            }
            let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
            let text =
                std::str::from_utf8(bytes).map_err(|_| "invalid SQLite catalog column name")?;
            budget.charge(bytes.len())?;
            columns.push(text.to_owned());
        }
        let mut rows: Vec<Vec<Value>> = Vec::new();
        loop {
            if self.deadline.expired() {
                return Err("SQLite catalog deadline exceeded");
            }
            match unsafe { ffi::sqlite3_step(statement.0) } {
                ffi::SQLITE_DONE => break,
                ffi::SQLITE_ROW => (),
                _ => return Err("SQLite catalog statement failed"),
            }
            if rows.len() >= row_limit {
                return Err("SQLite catalog row limit exceeded");
            }
            if rows.len() == rows.capacity() {
                let capacity = rows.capacity().max(4).saturating_mul(2).min(row_limit);
                budget.charge((capacity - rows.capacity()) * std::mem::size_of::<Vec<Value>>())?;
                rows.try_reserve_exact(capacity - rows.capacity())
                    .map_err(|_| "SQLite catalog allocation failed")?;
            }
            budget.charge(count * std::mem::size_of::<Value>())?;
            let mut row = Vec::with_capacity(count);
            for index in 0..count {
                let index = index as i32;
                let value = match unsafe { ffi::sqlite3_column_type(statement.0, index) } {
                    ffi::SQLITE_NULL => Value::Null,
                    ffi::SQLITE_INTEGER => {
                        Value::Integer(unsafe { ffi::sqlite3_column_int64(statement.0, index) })
                    }
                    ffi::SQLITE_FLOAT => {
                        let value = unsafe { ffi::sqlite3_column_double(statement.0, index) };
                        if !value.is_finite() {
                            return Err("non-finite SQLite catalog result");
                        }
                        Value::Real(value)
                    }
                    kind @ (ffi::SQLITE_TEXT | ffi::SQLITE_BLOB) => {
                        let pointer = if kind == ffi::SQLITE_TEXT {
                            unsafe { ffi::sqlite3_column_text(statement.0, index) }.cast::<u8>()
                        } else {
                            unsafe { ffi::sqlite3_column_blob(statement.0, index) }.cast::<u8>()
                        };
                        let size = usize::try_from(unsafe {
                            ffi::sqlite3_column_bytes(statement.0, index)
                        })
                        .map_err(|_| "invalid SQLite catalog value length")?;
                        if size > resources::MAX_RESULT_BYTES
                            || (pointer.is_null() && (size != 0 || kind == ffi::SQLITE_TEXT))
                            || unsafe { ffi::sqlite3_errcode(self.connection.db) }
                                == ffi::SQLITE_NOMEM
                        {
                            return Err("invalid SQLite catalog value");
                        }
                        let bytes = if size == 0 {
                            &[][..]
                        } else {
                            unsafe { std::slice::from_raw_parts(pointer, size) }
                        };
                        let bytes = budget.copy(bytes)?;
                        if kind == ffi::SQLITE_TEXT {
                            Value::Text(bytes)
                        } else {
                            Value::Blob(bytes)
                        }
                    }
                    _ => return Err("unknown SQLite catalog storage class"),
                };
                row.push(value);
            }
            rows.push(row);
        }
        if self.deadline.expired() {
            return Err("SQLite catalog deadline exceeded");
        }
        statement.finish()?;
        Ok(ResultSet { columns, rows })
    }

    fn named(&self, pragma: &str, name: &str) -> Result<ResultSet, &'static str> {
        let sql = CString::new(format!("PRAGMA main.{pragma}({})", quoted_name(name)?))
            .map_err(|_| "invalid SQLite catalog name")?;
        self.read(&sql, CATALOG_ROWS)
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
