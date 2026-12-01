//! Zero-dependency native SQLite 3 FFI wrapper.
//!
//! - On Windows, dynamically loads the OS-shipped `winsqlite3.dll` (SQLite 3.x with WAL,
//!   FTS5 + trigram tokenizer, STAT4, and `THREADSAFE=1`) via `LoadLibraryW` + `GetProcAddress`,
//!   requiring no C compiler or extra crates on either GNU or MSVC Rust toolchains.
//! - On Unix/macOS, links directly against the system `libsqlite3`.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::marker::PhantomData;
use std::path::Path;

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;
pub const SQLITE_NULL: c_int = 5;

const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

const SQLITE_TRANSIENT: isize = -1;

type FnOpenV2 = unsafe extern "system" fn(
    *const c_char,
    *mut *mut c_void,
    c_int,
    *const c_char,
) -> c_int;
type FnCloseV2 = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnBusyTimeout = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type FnExec = unsafe extern "system" fn(
    *mut c_void,
    *const c_char,
    *const c_void,
    *mut c_void,
    *mut *mut c_char,
) -> c_int;
type FnFree = unsafe extern "system" fn(*mut c_void);
type FnErrmsg = unsafe extern "system" fn(*mut c_void) -> *const c_char;
type FnChanges = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnLastInsertRowid = unsafe extern "system" fn(*mut c_void) -> i64;
type FnPrepareV2 = unsafe extern "system" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type FnStep = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnReset = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnClearBindings = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnFinalize = unsafe extern "system" fn(*mut c_void) -> c_int;
type FnBindInt64 = unsafe extern "system" fn(*mut c_void, c_int, i64) -> c_int;
type FnBindDouble = unsafe extern "system" fn(*mut c_void, c_int, f64) -> c_int;
type FnBindText =
    unsafe extern "system" fn(*mut c_void, c_int, *const c_char, c_int, isize) -> c_int;
type FnBindBlob =
    unsafe extern "system" fn(*mut c_void, c_int, *const c_void, c_int, isize) -> c_int;
type FnBindNull = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type FnColumnType = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type FnColumnInt64 = unsafe extern "system" fn(*mut c_void, c_int) -> i64;
type FnColumnDouble = unsafe extern "system" fn(*mut c_void, c_int) -> f64;
type FnColumnText = unsafe extern "system" fn(*mut c_void, c_int) -> *const u8;
type FnColumnBlob = unsafe extern "system" fn(*mut c_void, c_int) -> *const u8;
type FnColumnBytes = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;

#[derive(Clone, Copy)]
struct SqliteApi {
    open_v2: FnOpenV2,
    close_v2: FnCloseV2,
    busy_timeout: FnBusyTimeout,
    exec: FnExec,
    free: FnFree,
    errmsg: FnErrmsg,
    changes: FnChanges,
    last_insert_rowid: FnLastInsertRowid,
    prepare_v2: FnPrepareV2,
    step: FnStep,
    reset: FnReset,
    clear_bindings: FnClearBindings,
    finalize: FnFinalize,
    bind_int64: FnBindInt64,
    bind_double: FnBindDouble,
    bind_text: FnBindText,
    bind_blob: FnBindBlob,
    bind_null: FnBindNull,
    column_type: FnColumnType,
    column_int64: FnColumnInt64,
    column_double: FnColumnDouble,
    column_text: FnColumnText,
    column_blob: FnColumnBlob,
    column_bytes: FnColumnBytes,
}

#[cfg(windows)]
fn load_api() -> Result<SqliteApi, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
    }

    static API: OnceLock<Result<SqliteApi, String>> = OnceLock::new();
    API.get_or_init(|| {
        let try_load = |name: &str| -> *mut c_void {
            let wide: Vec<u16> = OsStr::new(name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            unsafe { LoadLibraryW(wide.as_ptr()) }
        };

        let mut handle = try_load("winsqlite3.dll");
        if handle.is_null() {
            handle = try_load("sqlite3.dll");
        }
        if handle.is_null() {
            return Err("Could not load winsqlite3.dll or sqlite3.dll".to_string());
        }

        macro_rules! load_sym {
            ($sym:literal, $ty:ty) => {{
                let ptr = unsafe { GetProcAddress(handle, $sym.as_ptr().cast()) };
                if ptr.is_null() {
                    return Err(format!(
                        "Missing SQLite symbol {:?}",
                        $sym.to_str().unwrap_or("?")
                    ));
                }
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }

        Ok(SqliteApi {
            open_v2: load_sym!(c"sqlite3_open_v2", FnOpenV2),
            close_v2: load_sym!(c"sqlite3_close_v2", FnCloseV2),
            busy_timeout: load_sym!(c"sqlite3_busy_timeout", FnBusyTimeout),
            exec: load_sym!(c"sqlite3_exec", FnExec),
            free: load_sym!(c"sqlite3_free", FnFree),
            errmsg: load_sym!(c"sqlite3_errmsg", FnErrmsg),
            changes: load_sym!(c"sqlite3_changes", FnChanges),
            last_insert_rowid: load_sym!(c"sqlite3_last_insert_rowid", FnLastInsertRowid),
            prepare_v2: load_sym!(c"sqlite3_prepare_v2", FnPrepareV2),
            step: load_sym!(c"sqlite3_step", FnStep),
            reset: load_sym!(c"sqlite3_reset", FnReset),
            clear_bindings: load_sym!(c"sqlite3_clear_bindings", FnClearBindings),
            finalize: load_sym!(c"sqlite3_finalize", FnFinalize),
            bind_int64: load_sym!(c"sqlite3_bind_int64", FnBindInt64),
            bind_double: load_sym!(c"sqlite3_bind_double", FnBindDouble),
            bind_text: load_sym!(c"sqlite3_bind_text", FnBindText),
            bind_blob: load_sym!(c"sqlite3_bind_blob", FnBindBlob),
            bind_null: load_sym!(c"sqlite3_bind_null", FnBindNull),
            column_type: load_sym!(c"sqlite3_column_type", FnColumnType),
            column_int64: load_sym!(c"sqlite3_column_int64", FnColumnInt64),
            column_double: load_sym!(c"sqlite3_column_double", FnColumnDouble),
            column_text: load_sym!(c"sqlite3_column_text", FnColumnText),
            column_blob: load_sym!(c"sqlite3_column_blob", FnColumnBlob),
            column_bytes: load_sym!(c"sqlite3_column_bytes", FnColumnBytes),
        })
    })
    .clone()
}

#[cfg(not(windows))]
fn load_api() -> Result<SqliteApi, String> {
    #[link(name = "sqlite3")]
    extern "system" {
        fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut c_void,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        fn sqlite3_close_v2(db: *mut c_void) -> c_int;
        fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
        fn sqlite3_exec(
            db: *mut c_void,
            sql: *const c_char,
            cb: *const c_void,
            arg: *mut c_void,
            errmsg: *mut *mut c_char,
        ) -> c_int;
        fn sqlite3_free(ptr: *mut c_void);
        fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
        fn sqlite3_changes(db: *mut c_void) -> c_int;
        fn sqlite3_last_insert_rowid(db: *mut c_void) -> i64;
        fn sqlite3_prepare_v2(
            db: *mut c_void,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut c_void,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_step(stmt: *mut c_void) -> c_int;
        fn sqlite3_reset(stmt: *mut c_void) -> c_int;
        fn sqlite3_clear_bindings(stmt: *mut c_void) -> c_int;
        fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
        fn sqlite3_bind_int64(stmt: *mut c_void, idx: c_int, val: i64) -> c_int;
        fn sqlite3_bind_double(stmt: *mut c_void, idx: c_int, val: f64) -> c_int;
        fn sqlite3_bind_text(
            stmt: *mut c_void,
            idx: c_int,
            val: *const c_char,
            n_bytes: c_int,
            destructor: isize,
        ) -> c_int;
        fn sqlite3_bind_blob(
            stmt: *mut c_void,
            idx: c_int,
            val: *const c_void,
            n_bytes: c_int,
            destructor: isize,
        ) -> c_int;
        fn sqlite3_bind_null(stmt: *mut c_void, idx: c_int) -> c_int;
        fn sqlite3_column_type(stmt: *mut c_void, col: c_int) -> c_int;
        fn sqlite3_column_int64(stmt: *mut c_void, col: c_int) -> i64;
        fn sqlite3_column_double(stmt: *mut c_void, col: c_int) -> f64;
        fn sqlite3_column_text(stmt: *mut c_void, col: c_int) -> *const u8;
        fn sqlite3_column_blob(stmt: *mut c_void, col: c_int) -> *const u8;
        fn sqlite3_column_bytes(stmt: *mut c_void, col: c_int) -> c_int;
    }

    Ok(SqliteApi {
        open_v2: sqlite3_open_v2,
        close_v2: sqlite3_close_v2,
        busy_timeout: sqlite3_busy_timeout,
        exec: sqlite3_exec,
        free: sqlite3_free,
        errmsg: sqlite3_errmsg,
        changes: sqlite3_changes,
        last_insert_rowid: sqlite3_last_insert_rowid,
        prepare_v2: sqlite3_prepare_v2,
        step: sqlite3_step,
        reset: sqlite3_reset,
        clear_bindings: sqlite3_clear_bindings,
        finalize: sqlite3_finalize,
        bind_int64: sqlite3_bind_int64,
        bind_double: sqlite3_bind_double,
        bind_text: sqlite3_bind_text,
        bind_blob: sqlite3_bind_blob,
        bind_null: sqlite3_bind_null,
        column_type: sqlite3_column_type,
        column_int64: sqlite3_column_int64,
        column_double: sqlite3_column_double,
        column_text: sqlite3_column_text,
        column_blob: sqlite3_column_blob,
        column_bytes: sqlite3_column_bytes,
    })
}

pub struct SqliteConn {
    api: SqliteApi,
    raw: *mut c_void,
}

// SQLite is opened with SQLITE_OPEN_FULLMUTEX (serialized thread safety) and owned by Mutex<CatalogDb>.
unsafe impl Send for SqliteConn {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepResult {
    Row,
    Done,
}

impl SqliteConn {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_flags(
            path,
            SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
        )
    }

    #[allow(dead_code)]
    pub fn open_readonly(path: &Path) -> Result<Self, String> {
        Self::open_with_flags(path, SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX)
    }

    fn open_with_flags(path: &Path, flags: c_int) -> Result<Self, String> {
        let api = load_api()?;
        let path_str = path.to_string_lossy();
        let c_path = CString::new(path_str.as_bytes())
            .map_err(|_| "Database path contains interior NUL byte".to_string())?;
        let mut raw: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (api.open_v2)(c_path.as_ptr(), &mut raw, flags, std::ptr::null()) };
        if rc != SQLITE_OK {
            let msg = if !raw.is_null() {
                let s = unsafe { CStr::from_ptr((api.errmsg)(raw)) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { (api.close_v2)(raw) };
                s
            } else {
                format!("sqlite3_open_v2 failed (code {rc})")
            };
            return Err(msg);
        }
        unsafe { (api.busy_timeout)(raw, 10_000) };
        Ok(Self { api, raw })
    }

    pub fn last_error(&self) -> String {
        let ptr = unsafe { (self.api.errmsg)(self.raw) };
        if ptr.is_null() {
            "Unknown SQLite error".to_string()
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    pub fn exec(&self, sql: &str) -> Result<(), String> {
        let c_sql = CString::new(sql).map_err(|_| "SQL contains NUL byte".to_string())?;
        let mut errmsg: *mut c_char = std::ptr::null_mut();
        let rc = unsafe {
            (self.api.exec)(
                self.raw,
                c_sql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut errmsg,
            )
        };
        if rc != SQLITE_OK {
            let msg = if !errmsg.is_null() {
                let s = unsafe { CStr::from_ptr(errmsg) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { (self.api.free)(errmsg.cast()) };
                s
            } else {
                self.last_error()
            };
            return Err(format!("SQLite exec error ({rc}): {msg}"));
        }
        Ok(())
    }

    pub fn prepare(&self, sql: &str) -> Result<SqliteStmt<'_>, String> {
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let rc = unsafe {
            (self.api.prepare_v2)(
                self.raw,
                sql.as_ptr().cast(),
                sql.len() as c_int,
                &mut stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(format!("SQLite prepare failed ({rc}): {}", self.last_error()));
        }
        Ok(SqliteStmt {
            conn: self,
            raw: stmt,
            _marker: PhantomData,
        })
    }

    pub fn transaction<T, F: FnOnce(&SqliteConn) -> Result<T, String>>(
        &self,
        f: F,
    ) -> Result<T, String> {
        self.exec("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.exec("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.exec("ROLLBACK");
                Err(e)
            }
        }
    }

    #[allow(dead_code)]
    pub fn changes(&self) -> usize {
        unsafe { (self.api.changes)(self.raw).max(0) as usize }
    }

    pub fn last_insert_rowid(&self) -> i64 {
        unsafe { (self.api.last_insert_rowid)(self.raw) }
    }
}

impl Drop for SqliteConn {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.api.close_v2)(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

pub struct SqliteStmt<'conn> {
    conn: &'conn SqliteConn,
    raw: *mut c_void,
    _marker: PhantomData<&'conn SqliteConn>,
}

impl<'conn> SqliteStmt<'conn> {
    pub fn reset(&mut self) {
        unsafe {
            (self.conn.api.reset)(self.raw);
            (self.conn.api.clear_bindings)(self.raw);
        }
    }

    pub fn bind_i64(&mut self, idx: i32, val: i64) -> Result<(), String> {
        let rc = unsafe { (self.conn.api.bind_int64)(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err(format!("bind_i64({idx}) failed: {}", self.conn.last_error()));
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn bind_f64(&mut self, idx: i32, val: f64) -> Result<(), String> {
        let rc = unsafe { (self.conn.api.bind_double)(self.raw, idx, val) };
        if rc != SQLITE_OK {
            return Err(format!("bind_f64({idx}) failed: {}", self.conn.last_error()));
        }
        Ok(())
    }

    pub fn bind_str(&mut self, idx: i32, val: &str) -> Result<(), String> {
        let ptr = if val.is_empty() {
            c"".as_ptr()
        } else {
            val.as_ptr().cast()
        };
        let rc = unsafe {
            (self.conn.api.bind_text)(self.raw, idx, ptr, val.len() as c_int, SQLITE_TRANSIENT)
        };
        if rc != SQLITE_OK {
            return Err(format!("bind_str({idx}) failed: {}", self.conn.last_error()));
        }
        Ok(())
    }

    pub fn bind_blob(&mut self, idx: i32, val: &[u8]) -> Result<(), String> {
        let ptr = if val.is_empty() {
            c"".as_ptr().cast()
        } else {
            val.as_ptr().cast()
        };
        let rc = unsafe {
            (self.conn.api.bind_blob)(self.raw, idx, ptr, val.len() as c_int, SQLITE_TRANSIENT)
        };
        if rc != SQLITE_OK {
            return Err(format!("bind_blob({idx}) failed: {}", self.conn.last_error()));
        }
        Ok(())
    }

    pub fn bind_null(&mut self, idx: i32) -> Result<(), String> {
        let rc = unsafe { (self.conn.api.bind_null)(self.raw, idx) };
        if rc != SQLITE_OK {
            return Err(format!("bind_null({idx}) failed: {}", self.conn.last_error()));
        }
        Ok(())
    }

    pub fn step(&mut self) -> Result<StepResult, String> {
        let rc = unsafe { (self.conn.api.step)(self.raw) };
        match rc {
            SQLITE_ROW => Ok(StepResult::Row),
            SQLITE_DONE => Ok(StepResult::Done),
            _ => Err(format!("SQLite step failed ({rc}): {}", self.conn.last_error())),
        }
    }

    pub fn execute(&mut self) -> Result<(), String> {
        match self.step()? {
            StepResult::Done | StepResult::Row => Ok(()),
        }
    }

    pub fn col_is_null(&self, col: i32) -> bool {
        unsafe { (self.conn.api.column_type)(self.raw, col) == SQLITE_NULL }
    }

    pub fn col_i64(&self, col: i32) -> i64 {
        unsafe { (self.conn.api.column_int64)(self.raw, col) }
    }

    #[allow(dead_code)]
    pub fn col_f64(&self, col: i32) -> f64 {
        unsafe { (self.conn.api.column_double)(self.raw, col) }
    }

    pub fn col_str(&self, col: i32) -> String {
        let ptr = unsafe { (self.conn.api.column_text)(self.raw, col) };
        if ptr.is_null() {
            return String::new();
        }
        let len = unsafe { (self.conn.api.column_bytes)(self.raw, col) };
        if len <= 0 {
            return String::new();
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        String::from_utf8_lossy(slice).into_owned()
    }

    pub fn col_blob(&self, col: i32) -> Option<Vec<u8>> {
        if self.col_is_null(col) {
            return None;
        }
        let ptr = unsafe { (self.conn.api.column_blob)(self.raw, col) };
        if ptr.is_null() {
            return Some(Vec::new());
        }
        let len = unsafe { (self.conn.api.column_bytes)(self.raw, col) };
        if len <= 0 {
            return Some(Vec::new());
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        Some(slice.to_vec())
    }
}

impl Drop for SqliteStmt<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.conn.api.finalize)(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
