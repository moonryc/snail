//! Unwired, capability-gated SQLite connection bootstrap.
//!
//! This module has no user-statement execution API. Its readiness token requires
//! owned-worker OS enforcement. Statement integration must separately implement
//! virtual-table/schema admission, prepare-tail/read-only checks, result bounds,
//! deadline progress/interrupt backstops and the reviewed sampling protocol.

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::{CStr, c_char, c_void};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use libsqlite3_sys as ffi;

mod catalog;
mod prepared;
mod statement;
pub(crate) use catalog::Catalog;
pub(crate) use prepared::Prepared;

use super::{authorization, boundary, resources, runtime, uri};

#[derive(Clone, Debug)]
pub struct SetupIdentity {
    pub runtime: runtime::RuntimeIdentity,
    pub limits: resources::ConnectionLimits,
    pub hard_heap_bytes: i64,
    pub cache_kib: i32,
    pub mmap_bytes: i64,
    pub temp_store_memory: bool,
    pub defensive: bool,
    pub trusted_schema: bool,
    pub extensions_enabled: bool,
}

/// Borrows the OS readiness token, which in turn borrows the owned snapshot.
/// Therefore safe code cannot clean up that snapshot while this handle exists.
pub struct Connection<'a> {
    db: *mut ffi::sqlite3,
    _ready: &'a boundary::Ready<'a>,
    _not_send: PhantomData<Rc<()>>,
    setup: OnceCell<SetupIdentity>,
    deadline_active: Cell<bool>,
    authorization: ManuallyDrop<Box<AuthorizerState>>,
}

struct AuthorizerState {
    scope: Cell<authorization::Scope>,
    poisoned: Cell<bool>,
    ordinary_tables: RefCell<Vec<String>>,
}

struct AuthorizationScope<'a> {
    state: &'a AuthorizerState,
    previous: authorization::Scope,
}

struct CandidateTableScope<'a> {
    state: &'a AuthorizerState,
}
impl Drop for CandidateTableScope<'_> {
    fn drop(&mut self) {
        if let Ok(mut tables) = self.state.ordinary_tables.try_borrow_mut() {
            tables.clear();
        } else {
            self.state.poisoned.set(true);
        }
    }
}

impl AuthorizerState {
    fn new() -> Self {
        Self {
            scope: Cell::new(authorization::Scope::Candidate),
            poisoned: Cell::new(false),
            ordinary_tables: RefCell::new(Vec::new()),
        }
    }

    // The only production caller must first validate opaque catalog facts and
    // the current snapshot. Keep this guard through VM finalization/reprepare.
    fn candidate(&self, table: &str) -> Result<CandidateTableScope<'_>, &'static str> {
        if self.poisoned.get()
            || self.scope.get() != authorization::Scope::Candidate
            || table.is_empty()
            || table.contains('\0')
            || table.len() > resources::MAX_SQL_BYTES as usize
        {
            return Err("invalid SQLite candidate table scope");
        }
        let mut tables = self
            .ordinary_tables
            .try_borrow_mut()
            .map_err(|_| "busy SQLite candidate table scope")?;
        if !tables.is_empty() {
            return Err("overlapping SQLite candidate statements");
        }
        let mut name = String::new();
        name.try_reserve_exact(table.len())
            .map_err(|_| "SQLite candidate table allocation failed")?;
        name.push_str(table);
        tables
            .try_reserve_exact(1)
            .map_err(|_| "SQLite candidate table allocation failed")?;
        tables.push(name);
        Ok(CandidateTableScope { state: self })
    }

    fn enter(&self, scope: authorization::Scope) -> Result<AuthorizationScope<'_>, &'static str> {
        if self.poisoned.get() || self.scope.get() != authorization::Scope::Candidate {
            return Err("overlapping SQLite authorizer scopes");
        }
        if scope == authorization::Scope::Catalog
            && !self
                .ordinary_tables
                .try_borrow()
                .map_err(|_| "busy SQLite authorizer")?
                .is_empty()
        {
            return Err("SQLite catalog overlaps a prepared candidate");
        }
        let previous = self.scope.replace(scope);
        Ok(AuthorizationScope {
            state: self,
            previous,
        })
    }
}

impl Drop for AuthorizationScope<'_> {
    fn drop(&mut self) {
        self.state.scope.set(self.previous);
    }
}

unsafe extern "C" fn authorizer(
    context: *mut c_void,
    action: i32,
    first: *const c_char,
    second: *const c_char,
    database: *const c_char,
    view: *const c_char,
) -> i32 {
    if context.is_null() {
        return ffi::SQLITE_DENY;
    }
    // The connection owns this stable allocation until its handle is closed.
    let state = unsafe { &*context.cast::<AuthorizerState>() };
    if state.poisoned.get() {
        return ffi::SQLITE_DENY;
    }
    let Ok(tables) = state.ordinary_tables.try_borrow() else {
        return ffi::SQLITE_DENY;
    };
    // SQLite owns these strings for the duration of this callback.
    unsafe fn text<'a>(ptr: *const c_char) -> Result<Option<&'a str>, ()> {
        if ptr.is_null() {
            Ok(None)
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_str()
                .map(Some)
                .map_err(|_| ())
        }
    }
    let (Ok(first), Ok(second), Ok(database), Ok(view)) = (
        unsafe { text(first) },
        unsafe { text(second) },
        unsafe { text(database) },
        unsafe { text(view) },
    ) else {
        return ffi::SQLITE_DENY;
    };
    let ordinary =
        first.is_some_and(|name| tables.iter().any(|table| table.eq_ignore_ascii_case(name)));
    let decision = authorization::scoped_action(
        state.scope.get(),
        authorization::Event {
            action,
            first,
            second,
            database,
            view,
        },
        ordinary,
    );
    if decision == authorization::Decision::Allow {
        ffi::SQLITE_OK
    } else {
        ffi::SQLITE_DENY
    }
}

impl<'a> Connection<'a> {
    /// Open only the snapshot bound to a verified worker capability. At present
    /// its issuer requires an identified owned worker and installed OS policy.
    /// Failed bootstrap closes the handle before returning.
    pub fn open(ready: &'a boundary::Ready<'a>) -> Result<Self, &'static str> {
        let info = runtime::identity()?;
        if !info
            .compile_options
            .iter()
            .any(|s| s == "ENABLE_COLUMN_METADATA")
            || !info.compile_options.iter().any(|s| s == "THREADSAFE=1")
            || !info.compile_options.iter().any(|s| s == "ENABLE_API_ARMOR")
            || info
                .compile_options
                .iter()
                .any(|s| s == "OMIT_PROGRESS_CALLBACK" || s == "OMIT_AUTHORIZATION")
            || unsafe { ffi::sqlite3_threadsafe() } != 1
        {
            return Err("SQLite build options are incompatible");
        }
        let snapshot = ready.snapshot();
        snapshot.validate()?;
        let canonical =
            std::fs::canonicalize(snapshot.path()).map_err(|_| "cannot resolve SQLite snapshot")?;
        if canonical != snapshot.path() {
            return Err("SQLite snapshot path changed");
        }
        let filename = uri::immutable_file_uri(&canonical)?;
        // This setting is process-global and is legal only inside the owned,
        // single-purpose worker represented by the readiness capability.
        let current_heap = unsafe { ffi::sqlite3_hard_heap_limit64(-1) };
        let heap = resources::bounded_heap(current_heap)?;
        unsafe {
            ffi::sqlite3_hard_heap_limit64(heap);
        }
        if unsafe { ffi::sqlite3_hard_heap_limit64(-1) } != heap {
            return Err("cannot enforce SQLite hard heap limit");
        }
        let mut db = ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_open_v2(
                filename.as_ptr(),
                &mut db,
                ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_URI | ffi::SQLITE_OPEN_NOFOLLOW,
                ptr::null(),
            )
        };
        if rc != ffi::SQLITE_OK || db.is_null() {
            if !db.is_null() && unsafe { ffi::sqlite3_close(db) } != ffi::SQLITE_OK {
                return Err("SQLite open failed and connection cleanup failed");
            }
            return Err("cannot open owned SQLite snapshot read-only");
        }
        let mut conn = Self {
            db,
            _ready: ready,
            _not_send: PhantomData,
            setup: OnceCell::new(),
            deadline_active: Cell::new(false),
            authorization: ManuallyDrop::new(Box::new(AuthorizerState::new())),
        };
        let result = match conn.deadline(resources::STATEMENT_TIMEOUT_MS) {
            Ok(deadline) => match conn.bootstrap(&canonical, info, heap) {
                Ok(()) if deadline.expired() => Err("SQLite connection setup deadline exceeded"),
                result => result,
            },
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            if conn.close_inner().is_err() {
                return Err("SQLite setup failed and connection cleanup failed");
            }
            return Err(error);
        }
        Ok(conn)
    }

    fn bootstrap(
        &self,
        canonical: &std::path::Path,
        info: runtime::RuntimeIdentity,
        heap: i64,
    ) -> Result<(), &'static str> {
        if unsafe { ffi::sqlite3_db_readonly(self.db, c"main".as_ptr()) } != 1 {
            return Err("SQLite snapshot is not read-only");
        }
        let actual = unsafe { ffi::sqlite3_db_filename(self.db, c"main".as_ptr()) };
        if actual.is_null()
            || unsafe { CStr::from_ptr(actual) }.to_bytes() != canonical.as_os_str().as_bytes()
        {
            return Err("SQLite opened a different snapshot");
        }
        self.config(ffi::SQLITE_DBCONFIG_DEFENSIVE, 1)?;
        self.config(ffi::SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0)?;
        if unsafe { ffi::sqlite3_enable_load_extension(self.db, 0) } != ffi::SQLITE_OK {
            return Err("cannot disable SQLite extension loading");
        }
        self.config(ffi::SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION, 0)?;
        // Do not increase a pre-existing cache allowance: refuse rather than
        // silently produce connections with different cache budgets.
        let prior_cache = self.read_static_integer(c"PRAGMA cache_size")?;
        let page_size = self.read_static_integer(c"PRAGMA page_size")?;
        let prior_cache_bytes = if prior_cache < 0 {
            prior_cache.checked_neg().and_then(|n| n.checked_mul(1024))
        } else {
            prior_cache.checked_mul(page_size)
        }
        .filter(|n| *n > 0)
        .ok_or("invalid SQLite existing cache size")?;
        if page_size <= 0 || prior_cache_bytes < i64::from(resources::CACHE_KIB) * 1024 {
            return Err("SQLite existing cache budget is below the fixed budget");
        }
        self.exec_static(c"PRAGMA threads=0")?;
        if self.read_static_integer(c"PRAGMA threads")? != 0 {
            return Err("cannot disable SQLite worker threads");
        }
        self.exec_static(c"PRAGMA temp_store=MEMORY")?;
        self.exec_static(c"PRAGMA cache_size=-1024")?;
        self.exec_static(c"PRAGMA mmap_size=0")?;
        if self.read_static_integer(c"PRAGMA temp_store")? != 2
            || self.read_static_integer(c"PRAGMA cache_size")? != -(resources::CACHE_KIB as i64)
            || self.read_static_integer(c"PRAGMA mmap_size")? != 0
        {
            return Err("cannot enforce SQLite connection settings");
        }
        let current = resources::ConnectionLimits {
            length: self.limit(ffi::SQLITE_LIMIT_LENGTH, -1),
            sql_length: self.limit(ffi::SQLITE_LIMIT_SQL_LENGTH, -1),
            expression_depth: self.limit(ffi::SQLITE_LIMIT_EXPR_DEPTH, -1),
            compound_select: self.limit(ffi::SQLITE_LIMIT_COMPOUND_SELECT, -1),
            variables: self.limit(ffi::SQLITE_LIMIT_VARIABLE_NUMBER, -1),
        };
        let limits = current.bounded()?;
        for (kind, value) in [
            (ffi::SQLITE_LIMIT_LENGTH, limits.length),
            (ffi::SQLITE_LIMIT_SQL_LENGTH, limits.sql_length),
            (ffi::SQLITE_LIMIT_EXPR_DEPTH, limits.expression_depth),
            (ffi::SQLITE_LIMIT_COMPOUND_SELECT, limits.compound_select),
            (ffi::SQLITE_LIMIT_VARIABLE_NUMBER, limits.variables),
        ] {
            self.limit(kind, value);
            if self.limit(kind, -1) != value {
                return Err("cannot enforce SQLite connection limit");
            }
        }
        if unsafe {
            ffi::sqlite3_set_authorizer(
                self.db,
                Some(authorizer),
                (&**self.authorization as *const AuthorizerState)
                    .cast_mut()
                    .cast(),
            )
        } != ffi::SQLITE_OK
        {
            return Err("cannot install SQLite authorizer");
        }
        // Detect observed changes across open/bootstrap; this does not make
        // same-UID entry replacement atomic.
        self._ready.snapshot().validate()?;
        self.setup
            .set(SetupIdentity {
                runtime: info,
                limits,
                hard_heap_bytes: heap,
                cache_kib: resources::CACHE_KIB,
                mmap_bytes: 0,
                temp_store_memory: true,
                defensive: true,
                trusted_schema: false,
                extensions_enabled: false,
            })
            .map_err(|_| "duplicate SQLite connection setup")?;
        Ok(())
    }

    fn limit(&self, kind: i32, value: i32) -> i32 {
        unsafe { ffi::sqlite3_limit(self.db, kind, value) }
    }

    fn config(&self, option: i32, value: i32) -> Result<(), &'static str> {
        let mut result = -1i32;
        // These documented sqlite3_db_config operations take int, int*.
        if unsafe { ffi::sqlite3_db_config(self.db, option, value, &mut result as *mut i32) }
            != ffi::SQLITE_OK
            || result != value
        {
            return Err("cannot set SQLite defensive configuration");
        }
        result = -1;
        if unsafe { ffi::sqlite3_db_config(self.db, option, -1i32, &mut result as *mut i32) }
            != ffi::SQLITE_OK
            || result != value
        {
            return Err("cannot verify SQLite defensive configuration");
        }
        Ok(())
    }

    fn exec_static(&self, sql: &CStr) -> Result<(), &'static str> {
        if unsafe {
            ffi::sqlite3_exec(
                self.db,
                sql.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } != ffi::SQLITE_OK
        {
            return Err("cannot set SQLite connection configuration");
        }
        Ok(())
    }

    fn read_static_integer(&self, sql: &CStr) -> Result<i64, &'static str> {
        let mut stmt = ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_prepare_v2(self.db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut())
        };
        if rc != ffi::SQLITE_OK || stmt.is_null() {
            if !stmt.is_null() {
                unsafe {
                    ffi::sqlite3_finalize(stmt);
                }
            }
            return Err("cannot inspect SQLite connection configuration");
        }
        struct Statement(*mut ffi::sqlite3_stmt);
        impl Drop for Statement {
            fn drop(&mut self) {
                unsafe {
                    ffi::sqlite3_finalize(self.0);
                }
            }
        }
        let stmt = Statement(stmt);
        if unsafe { ffi::sqlite3_step(stmt.0) } != ffi::SQLITE_ROW
            || unsafe { ffi::sqlite3_column_count(stmt.0) } != 1
            || unsafe { ffi::sqlite3_column_type(stmt.0, 0) } != ffi::SQLITE_INTEGER
        {
            return Err("invalid SQLite configuration response");
        }
        let value = unsafe { ffi::sqlite3_column_int64(stmt.0, 0) };
        if unsafe { ffi::sqlite3_step(stmt.0) } != ffi::SQLITE_DONE {
            return Err("invalid SQLite configuration response");
        }
        Ok(value)
    }

    pub fn setup_identity(&self) -> Option<&SetupIdentity> {
        self.setup.get()
    }

    /// Install a non-increasing operation deadline; the parent wall deadline,
    /// interrupt and worker termination remain mandatory independent backstops.
    pub fn deadline(&self, timeout_ms: u64) -> Result<DeadlineGuard<'_, 'a>, &'static str> {
        if self.authorization.poisoned.get()
            || timeout_ms == 0
            || timeout_ms > resources::STATEMENT_TIMEOUT_MS
        {
            return Err("invalid SQLite operation deadline");
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(timeout_ms))
            .ok_or("invalid SQLite operation deadline")?;
        if self.deadline_active.replace(true) {
            return Err("overlapping SQLite operation deadlines");
        }
        let mut state = Box::new(DeadlineState { deadline });
        let pointer = (&mut *state as *mut DeadlineState).cast::<c_void>();
        unsafe {
            ffi::sqlite3_progress_handler(self.db, 1000, Some(progress), pointer);
        }
        Ok(DeadlineGuard {
            connection: self,
            state,
        })
    }
    fn close_inner(&mut self) -> Result<(), &'static str> {
        if self.db.is_null() {
            return Ok(());
        }
        if unsafe { ffi::sqlite3_close(self.db) } != ffi::SQLITE_OK {
            return Err("cannot close SQLite connection");
        }
        self.db = ptr::null_mut();
        Ok(())
    }
    pub fn close(mut self) -> Result<(), &'static str> {
        self.close_inner()
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        if self.close_inner().is_ok() {
            // The handle can no longer invoke its callback after a successful close.
            unsafe { ManuallyDrop::drop(&mut self.authorization) };
        }
        // An unexpected busy handle retains its callback allocation. Explicit
        // close reports failure; the owned worker must terminate, never continue.
    }
}

struct DeadlineState {
    deadline: Instant,
}

unsafe extern "C" fn progress(context: *mut c_void) -> i32 {
    if context.is_null() {
        return 1;
    }
    // The guard owns this stable allocation until after it unregisters the handler.
    let state = unsafe { &*(context.cast::<DeadlineState>()) };
    i32::from(Instant::now() >= state.deadline)
}

/// Pins callback state and excludes overlapping deadlines and connection close.
pub struct DeadlineGuard<'connection, 'ready> {
    connection: &'connection Connection<'ready>,
    state: Box<DeadlineState>,
}

impl DeadlineGuard<'_, '_> {
    pub fn expired(&self) -> bool {
        Instant::now() >= self.state.deadline
    }
}

impl Drop for DeadlineGuard<'_, '_> {
    fn drop(&mut self) {
        unsafe {
            ffi::sqlite3_progress_handler(self.connection.db, 0, None, ptr::null_mut());
        }
        self.connection.deadline_active.set(false);
    }
}

#[cfg(test)]
mod authorization_scope_tests {
    use super::*;

    #[test]
    fn candidate_scope_pins_one_table_and_allows_only_private_driver_overrides() {
        let state = AuthorizerState::new();
        let candidate = state.candidate("records").unwrap();
        assert_eq!(&*state.ordinary_tables.borrow(), &["records"]);
        assert!(state.candidate("other").is_err());
        assert!(state.enter(authorization::Scope::Catalog).is_err());
        {
            let _driver = state.enter(authorization::Scope::Begin).unwrap();
            assert!(state.candidate("other").is_err());
            assert_eq!(state.scope.get(), authorization::Scope::Begin);
            assert_eq!(&*state.ordinary_tables.borrow(), &["records"]);
        }
        assert_eq!(state.scope.get(), authorization::Scope::Candidate);
        drop(candidate);
        assert!(state.ordinary_tables.borrow().is_empty());
        assert!(state.enter(authorization::Scope::Catalog).is_ok());
    }

    #[test]
    fn candidate_scope_cleanup_conflict_poison_is_permanent() {
        let state = AuthorizerState::new();
        let candidate = state.candidate("records").unwrap();
        let busy = state.ordinary_tables.borrow_mut();
        drop(candidate);
        drop(busy);
        assert!(state.poisoned.get());
        assert!(state.candidate("records").is_err());
        assert!(state.enter(authorization::Scope::Rollback).is_err());
    }

    #[test]
    fn scope_restores_candidate_mode_on_error_without_opening_sqlite() {
        let state = AuthorizerState::new();
        fn fail(state: &AuthorizerState) -> Result<(), &'static str> {
            let _scope = state.enter(authorization::Scope::Catalog)?;
            assert_eq!(state.scope.get(), authorization::Scope::Catalog);
            assert!(state.enter(authorization::Scope::Begin).is_err());
            Err("metadata unavailable")
        }
        assert!(fail(&state).is_err());
        assert_eq!(state.scope.get(), authorization::Scope::Candidate);
        assert!(state.ordinary_tables.borrow().is_empty());
    }
}
