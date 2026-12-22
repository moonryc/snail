//! Private native statement ownership and bounded typed materialization.
use super::*;
use crate::sqlite::result::{Cell as Value, ResultSet};

// Its connection borrow prevents checked close while a VM remains live.
pub(super) struct RawStatement<'connection, 'ready> {
    pub(super) raw: *mut ffi::sqlite3_stmt,
    pub(super) connection: &'connection Connection<'ready>,
}

impl<'ready> Connection<'ready> {
    // Caller must hold the matching private catalog or admitted-table scope.
    pub(super) fn prepare_native(
        &self,
        sql: &CStr,
    ) -> Result<RawStatement<'_, 'ready>, &'static str> {
        if sql.to_bytes().len() > resources::MAX_SQL_BYTES as usize {
            return Err("SQLite SQL length limit exceeded");
        }
        let mut raw = ptr::null_mut();
        let mut tail = ptr::null();
        let rc =
            unsafe { ffi::sqlite3_prepare_v3(self.db, sql.as_ptr(), -1, 0, &mut raw, &mut tail) };
        let statement = RawStatement {
            raw,
            connection: self,
        };
        let start = sql.as_ptr() as usize;
        let end = start
            .checked_add(sql.to_bytes().len())
            .ok_or("invalid SQLite SQL extent")?;
        if rc != ffi::SQLITE_OK
            || statement.raw.is_null()
            || tail.is_null()
            || !(start..=end).contains(&(tail as usize))
            || unsafe { ffi::sqlite3_stmt_readonly(statement.raw) } != 1
        {
            return Err("cannot prepare a read-only SQLite statement");
        }
        if tail as usize != end {
            let mut extra = ptr::null_mut();
            let mut rest = ptr::null();
            let rc =
                unsafe { ffi::sqlite3_prepare_v3(self.db, tail, -1, 0, &mut extra, &mut rest) };
            let extra = RawStatement {
                raw: extra,
                connection: self,
            };
            if rc != ffi::SQLITE_OK || !extra.raw.is_null() || rest as usize != end {
                return Err("SQLite SQL contains an executable or invalid tail");
            }
        }
        Ok(statement)
    }
}

impl RawStatement<'_, '_> {
    pub(super) fn finish(mut self) -> Result<(), &'static str> {
        let raw = std::mem::replace(&mut self.raw, ptr::null_mut());
        if unsafe { ffi::sqlite3_finalize(raw) } != ffi::SQLITE_OK {
            self.connection.authorization.poisoned.set(true);
            return Err("cannot finalize SQLite statement");
        }
        Ok(())
    }
    pub(super) fn materialize(
        &mut self,
        deadline: &DeadlineGuard<'_, '_>,
        row_limit: usize,
        column_limit: usize,
    ) -> Result<ResultSet, &'static str> {
        if row_limit == 0
            || row_limit > resources::MAX_RESULT_ROWS
            || column_limit == 0
            || column_limit > 64
        {
            return Err("invalid SQLite materialization bounds");
        }
        let count = usize::try_from(unsafe { ffi::sqlite3_column_count(self.raw) })
            .ok()
            .filter(|count| (1..=column_limit).contains(count))
            .ok_or("invalid SQLite result column count")?;
        let mut budget = AllocationBudget(0);
        budget.charge(std::mem::size_of::<ResultSet>() + count * std::mem::size_of::<String>())?;
        let mut columns = Vec::with_capacity(count);
        for index in 0..count {
            let name = unsafe { ffi::sqlite3_column_name(self.raw, index as i32) };
            if name.is_null() {
                return Err("missing SQLite result column name");
            }
            let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
            let text =
                std::str::from_utf8(bytes).map_err(|_| "invalid SQLite result column name")?;
            columns.push(
                String::from_utf8(budget.copy(text.as_bytes())?)
                    .map_err(|_| "invalid SQLite result column name")?,
            );
        }
        let mut rows: Vec<Vec<Value>> = Vec::new();
        loop {
            if deadline.expired() {
                return Err("SQLite result deadline exceeded");
            }
            match unsafe { ffi::sqlite3_step(self.raw) } {
                ffi::SQLITE_DONE => break,
                ffi::SQLITE_ROW => (),
                _ => return Err("SQLite result statement failed"),
            }
            if unsafe { ffi::sqlite3_column_count(self.raw) } != count as i32 {
                return Err("SQLite result column count changed");
            }
            if rows.len() >= row_limit {
                return Err("SQLite result row limit exceeded");
            }
            if rows.len() == rows.capacity() {
                let capacity = rows.capacity().max(4).saturating_mul(2).min(row_limit);
                budget.charge((capacity - rows.capacity()) * std::mem::size_of::<Vec<Value>>())?;
                rows.try_reserve_exact(capacity - rows.capacity())
                    .map_err(|_| "SQLite result allocation failed")?;
                budget.charge((rows.capacity() - capacity) * std::mem::size_of::<Vec<Value>>())?;
            }
            budget.charge(count * std::mem::size_of::<Value>())?;
            let mut row = Vec::with_capacity(count);
            for index in 0..count {
                let index = index as i32;
                let value = match unsafe { ffi::sqlite3_column_type(self.raw, index) } {
                    ffi::SQLITE_NULL => Value::Null,
                    ffi::SQLITE_INTEGER => {
                        Value::Integer(unsafe { ffi::sqlite3_column_int64(self.raw, index) })
                    }
                    ffi::SQLITE_FLOAT => {
                        let value = unsafe { ffi::sqlite3_column_double(self.raw, index) };
                        if !value.is_finite() {
                            return Err("non-finite SQLite result result");
                        }
                        Value::Real(value)
                    }
                    kind @ (ffi::SQLITE_TEXT | ffi::SQLITE_BLOB) => {
                        let pointer = if kind == ffi::SQLITE_TEXT {
                            unsafe { ffi::sqlite3_column_text(self.raw, index) }.cast::<u8>()
                        } else {
                            unsafe { ffi::sqlite3_column_blob(self.raw, index) }.cast::<u8>()
                        };
                        let size =
                            usize::try_from(unsafe { ffi::sqlite3_column_bytes(self.raw, index) })
                                .map_err(|_| "invalid SQLite result value length")?;
                        if size > resources::MAX_RESULT_BYTES
                            || (pointer.is_null() && (size != 0 || kind == ffi::SQLITE_TEXT))
                            || unsafe { ffi::sqlite3_errcode(self.connection.db) }
                                == ffi::SQLITE_NOMEM
                        {
                            return Err("invalid SQLite result value");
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
                    _ => return Err("unknown SQLite result storage class"),
                };
                row.push(value);
            }
            rows.push(row);
        }
        if deadline.expired() || unsafe { ffi::sqlite3_stmt_readonly(self.raw) } != 1 {
            return Err("SQLite result deadline expired or readonly flag changed");
        }
        Ok(ResultSet { columns, rows })
    }
}
impl Drop for RawStatement<'_, '_> {
    fn drop(&mut self) {
        if !self.raw.is_null() && unsafe { ffi::sqlite3_finalize(self.raw) } != ffi::SQLITE_OK {
            self.connection.authorization.poisoned.set(true);
        }
    }
}

pub(super) struct AllocationBudget(pub(super) usize);
impl AllocationBudget {
    pub(super) fn charge(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.0 = self
            .0
            .checked_add(bytes)
            .filter(|total| *total <= resources::MAX_RESULT_BYTES)
            .ok_or("SQLite result allocation limit exceeded")?;
        Ok(())
    }
    pub(super) fn copy(&mut self, bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
        self.charge(bytes.len())?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(bytes.len())
            .map_err(|_| "SQLite result allocation failed")?;
        self.charge(result.capacity() - bytes.len())?;
        result.extend_from_slice(bytes);
        Ok(result)
    }
}
