//! Opaque-admission-bound read-only statements. No caller-supplied schema DTO
//! or statement string can grant a catalog/transaction authorizer scope.
use super::statement::RawStatement;
use super::*;
use crate::sqlite::admission::{AdmissionFacts, VerifiedSchema};
use crate::sqlite::parameters::Parameter;
use crate::sqlite::result::ResultSet;
use crate::sqlite::snapshot::ImageStamp;
use std::ffi::CString;

pub(crate) struct Prepared<'connection, 'ready> {
    // Field order matters: finalize before removing the read-table capability.
    statement: RawStatement<'connection, 'ready>,
    _table: CandidateTableScope<'connection>,
    stamp: ImageStamp,
    parameters: usize,
    ordered: bool,
}

pub(crate) struct Invocation {
    pub result: ResultSet,
    pub elapsed: Duration,
}

pub(crate) struct Batch<'batch, 'connection, 'ready> {
    prepared: &'batch mut Prepared<'connection, 'ready>,
    transaction: Transaction<'connection, 'ready>,
}

struct Transaction<'connection, 'ready> {
    connection: &'connection Connection<'ready>,
    active: bool,
}

impl<'ready> Connection<'ready> {
    pub(crate) fn prepare(
        &self,
        sql: &str,
        schema: &VerifiedSchema,
        facts: AdmissionFacts,
        parameters: usize,
        ordered: bool,
    ) -> Result<Prepared<'_, 'ready>, &'static str> {
        let stamp = self._ready.snapshot().revalidated_stamp()?;
        if !schema.matches_image(&stamp)
            || !facts.matches(sql, schema)
            || parameters > resources::MAX_VARIABLES as usize
            || (ordered && !(facts.ordered() && facts.total_order()))
        {
            return Err("SQLite preparation does not match verified admission facts");
        }
        let sql = CString::new(sql).map_err(|_| "SQLite SQL contains a NUL byte")?;
        let deadline = self.deadline(resources::STATEMENT_TIMEOUT_MS)?;
        let table = self.authorization.candidate(facts.table_name())?;
        let statement = self.prepare_native(&sql)?;
        if usize::try_from(unsafe { ffi::sqlite3_bind_parameter_count(statement.raw) }).ok()
            != Some(parameters)
            || !(1..=64).contains(&unsafe { ffi::sqlite3_column_count(statement.raw) })
            || deadline.expired()
        {
            return Err("SQLite prepared parameter/column count or deadline mismatch");
        }
        if self._ready.snapshot().revalidated_stamp()? != stamp || deadline.expired() {
            return Err("SQLite image changed or preparation deadline expired");
        }
        Ok(Prepared {
            statement,
            _table: table,
            stamp,
            parameters,
            ordered,
        })
    }

    fn begin(&self) -> Result<Transaction<'_, 'ready>, &'static str> {
        if unsafe { ffi::sqlite3_get_autocommit(self.db) } != 1 {
            return Err("SQLite transaction already active");
        }
        let deadline = self.deadline(resources::STATEMENT_TIMEOUT_MS)?;
        let scope = self.authorization.enter(authorization::Scope::Begin)?;
        let started = self.exec_static(c"BEGIN");
        drop(scope);
        let valid = started.is_ok()
            && unsafe { ffi::sqlite3_get_autocommit(self.db) } == 0
            && !deadline.expired();
        drop(deadline);
        // Even an uncertain BEGIN must get a rollback attempt before close.
        let transaction = Transaction {
            connection: self,
            active: true,
        };
        if !valid {
            return Err("cannot begin SQLite read-only transaction");
        }
        Ok(transaction)
    }
}

impl Transaction<'_, '_> {
    fn rollback(&mut self) -> Result<(), &'static str> {
        if !self.active {
            return Ok(());
        }
        let deadline = self.connection.deadline(resources::STATEMENT_TIMEOUT_MS)?;
        let scope = self
            .connection
            .authorization
            .enter(authorization::Scope::Rollback)?;
        let result = self.connection.exec_static(c"ROLLBACK");
        drop(scope);
        if result.is_err()
            || unsafe { ffi::sqlite3_get_autocommit(self.connection.db) } != 1
            || deadline.expired()
        {
            self.connection.authorization.poisoned.set(true);
            return Err("cannot roll back SQLite read-only transaction");
        }
        self.active = false;
        Ok(())
    }
}
impl Drop for Transaction<'_, '_> {
    fn drop(&mut self) {
        if self.active && self.rollback().is_err() {
            self.connection.authorization.poisoned.set(true);
        }
    }
}

impl<'connection, 'ready> Prepared<'connection, 'ready> {
    fn check_image(&self) -> Result<(), &'static str> {
        if self
            .statement
            .connection
            ._ready
            .snapshot()
            .revalidated_stamp()
            .ok()
            .as_ref()
            != Some(&self.stamp)
        {
            self.statement.connection.authorization.poisoned.set(true);
            return Err("SQLite prepared image changed");
        }
        Ok(())
    }
    pub(crate) fn ordered(&self) -> bool {
        self.ordered
    }

    /// Image checks and BEGIN are outside invocation timing. A live batch pins
    /// the VM and read transaction; safe code cannot finalize it mid-round.
    pub(crate) fn batch(&mut self) -> Result<Batch<'_, 'connection, 'ready>, &'static str> {
        self.check_image()?;
        let connection: &'connection Connection<'ready> = self.statement.connection;
        let transaction = connection.begin()?;
        Ok(Batch {
            prepared: self,
            transaction,
        })
    }

    pub(crate) fn finish(self) -> Result<(), &'static str> {
        let Self {
            statement, _table, ..
        } = self;
        let connection = statement.connection;
        let result = statement.finish();
        drop(_table);
        if connection.authorization.poisoned.get() {
            return Err("SQLite prepared session is poisoned");
        }
        result
    }
}

fn bind(statement: *mut ffi::sqlite3_stmt, arguments: &[Parameter]) -> Result<(), &'static str> {
    let mut bytes = 0usize;
    for (index, value) in arguments.iter().enumerate() {
        let size = match value {
            Parameter::Null => 0,
            Parameter::Integer(_) | Parameter::Real(_) => 8,
            Parameter::Text(value) => value.len(),
            Parameter::Blob(value) => value.len(),
        };
        bytes = bytes
            .checked_add(size)
            .filter(|value| *value <= resources::MAX_VALUE_BYTES as usize)
            .ok_or("SQLite bound argument byte limit exceeded")?;
        let index = i32::try_from(index + 1).map_err(|_| "invalid SQLite parameter index")?;
        let rc = match value {
            Parameter::Null => unsafe { ffi::sqlite3_bind_null(statement, index) },
            Parameter::Integer(value) => unsafe {
                ffi::sqlite3_bind_int64(statement, index, *value)
            },
            Parameter::Real(value) => {
                if !value.is_finite() {
                    return Err("non-finite SQLite parameter");
                }
                unsafe { ffi::sqlite3_bind_double(statement, index, *value) }
            }
            Parameter::Text(value) => {
                let pointer = if value.is_empty() {
                    c"".as_ptr()
                } else {
                    value.as_ptr().cast()
                };
                unsafe {
                    ffi::sqlite3_bind_text64(
                        statement,
                        index,
                        pointer,
                        value.len() as u64,
                        ffi::SQLITE_TRANSIENT(),
                        ffi::SQLITE_UTF8 as u8,
                    )
                }
            }
            Parameter::Blob(value) if value.is_empty() => unsafe {
                ffi::sqlite3_bind_zeroblob64(statement, index, 0)
            },
            Parameter::Blob(value) => unsafe {
                ffi::sqlite3_bind_blob64(
                    statement,
                    index,
                    value.as_ptr().cast(),
                    value.len() as u64,
                    ffi::SQLITE_TRANSIENT(),
                )
            },
        };
        if rc != ffi::SQLITE_OK {
            return Err("cannot bind typed SQLite parameter");
        }
    }
    Ok(())
}

impl Batch<'_, '_, '_> {
    pub(crate) fn run(&mut self, arguments: &[Parameter]) -> Result<Invocation, &'static str> {
        let connection = self.prepared.statement.connection;
        if connection.authorization.poisoned.get()
            || !self.transaction.active
            || unsafe { ffi::sqlite3_get_autocommit(connection.db) } != 0
            || arguments.len() != self.prepared.parameters
        {
            connection.authorization.poisoned.set(true);
            return Err("SQLite invocation is outside its validated batch or has wrong arity");
        }
        let deadline = connection.deadline(resources::STATEMENT_TIMEOUT_MS)?;
        let started = Instant::now();
        let result = bind(self.prepared.statement.raw, arguments).and_then(|_| {
            self.prepared
                .statement
                .materialize(&deadline, resources::MAX_RESULT_ROWS, 64)
        });
        // Both cleanup operations are timed and attempted even after bind/step/
        // materialization failure. No equal resource failures are comparable.
        let reset = unsafe { ffi::sqlite3_reset(self.prepared.statement.raw) };
        let clear = unsafe { ffi::sqlite3_clear_bindings(self.prepared.statement.raw) };
        let elapsed = started.elapsed();
        if result.is_err()
            || reset != ffi::SQLITE_OK
            || clear != ffi::SQLITE_OK
            || deadline.expired()
        {
            connection.authorization.poisoned.set(true);
            return Err("SQLite invocation failed or exceeded its resource bounds");
        }
        Ok(Invocation {
            result: result?,
            elapsed,
        })
    }

    /// A round is not complete until explicit rollback and image revalidation
    /// both succeed. Callers must not publish partial-batch timing evidence.
    pub(crate) fn finish(mut self) -> Result<(), &'static str> {
        let rollback = self.transaction.rollback();
        let image = self.prepared.check_image();
        rollback.and(image)
    }
}
