//! `std/db` (v0.5, Rust-only) — SQLite access under capability
//! `!FS` (dispatch namespace `DB`, mockable via `DB.mock({...})`).
//!
//! Linking: `build.rs` probes for a linkable system sqlite3 at
//! build time (`-lsqlite3`, else `-l:libsqlite3.so.0` on glibc
//! hosts) and sets cfg `rift_has_sqlite`; musl/static and other
//! targets get a clean stub (real open -> E903, mocks still work).
//! The interpreter NEVER dlopens libsqlite3 at runtime (the
//! v0.3/v0.4 +crt-static segfault lesson); the native backend
//! links `-lsqlite3` at program build time instead.
//!
//! Queries are parameterized only (bind_*), never string-spliced.

use std::cell::RefCell;
use std::ffi::CString;
use std::rc::Rc;

use crate::runtime::{fs_path, Ctx, MockHandler};
use crate::trap::{RiftTrap, TResult};
use crate::val::{py_str, Value};

#[cfg(rift_has_sqlite)]
mod ffi {
    use std::ffi::{c_char, c_double, c_int, c_longlong, c_void};
    #[allow(dead_code)]
    pub type Sqlite3 = c_void;
    #[allow(dead_code)]
    pub type Stmt = c_void;
    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_OPEN_READWRITE: c_int = 0x2;
    pub const SQLITE_OPEN_CREATE: c_int = 0x4;
    pub const SQLITE_INTEGER: c_int = 1;
    pub const SQLITE_FLOAT: c_int = 2;
    pub const SQLITE_TEXT: c_int = 3;
    pub const SQLITE_NULL: c_int = 5;
    extern "C" {
        pub fn sqlite3_open_v2(
            filename: *const c_char,
            db: *mut *mut Sqlite3,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        pub fn sqlite3_prepare_v2(
            db: *mut Sqlite3,
            sql: *const c_char,
            nbyte: c_int,
            stmt: *mut *mut Stmt,
            tail: *mut *const c_char,
        ) -> c_int;
        pub fn sqlite3_bind_null(stmt: *mut Stmt, idx: c_int) -> c_int;
        pub fn sqlite3_bind_int64(stmt: *mut Stmt, idx: c_int, v: c_longlong) -> c_int;
        pub fn sqlite3_bind_double(stmt: *mut Stmt, idx: c_int, v: c_double) -> c_int;
        pub fn sqlite3_bind_text(
            stmt: *mut Stmt,
            idx: c_int,
            text: *const c_char,
            n: c_int,
            dtor: *mut c_void,
        ) -> c_int;
        pub fn sqlite3_step(stmt: *mut Stmt) -> c_int;
        pub fn sqlite3_column_count(stmt: *mut Stmt) -> c_int;
        pub fn sqlite3_column_type(stmt: *mut Stmt, i: c_int) -> c_int;
        pub fn sqlite3_column_int64(stmt: *mut Stmt, i: c_int) -> c_longlong;
        pub fn sqlite3_column_double(stmt: *mut Stmt, i: c_int) -> c_double;
        pub fn sqlite3_column_text(stmt: *mut Stmt, i: c_int) -> *const u8;
        pub fn sqlite3_column_bytes(stmt: *mut Stmt, i: c_int) -> c_int;
        pub fn sqlite3_finalize(stmt: *mut Stmt) -> c_int;
        pub fn sqlite3_close(db: *mut Sqlite3) -> c_int;
        pub fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
        pub fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
    }
    /// SQLITE_TRANSIENT as a destructor pointer.
    pub fn transient() -> *mut c_void {
        (-1_isize) as *mut c_void
    }
}

#[derive(Debug, Clone)]
pub enum DbParam {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}

pub struct DbHandle {
    ptr: *mut std::ffi::c_void,
}

impl DbHandle {
    pub fn fake() -> DbHandle {
        DbHandle {
            ptr: std::ptr::null_mut(),
        }
    }
    pub fn is_fake(&self) -> bool {
        self.ptr.is_null()
    }
    fn close(&mut self) {
        if !self.ptr.is_null() {
            #[cfg(rift_has_sqlite)]
            unsafe {
                ffi::sqlite3_close(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

impl Drop for DbHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn errmsg(db: *mut std::ffi::c_void, rc: i32) -> String {
    #[cfg(rift_has_sqlite)]
    unsafe {
        let p = ffi::sqlite3_errmsg(db);
        if !p.is_null() {
            return std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
        }
    }
    #[cfg(not(rift_has_sqlite))]
    let _ = db;
    format!("sqlite error {}", rc)
}

#[cfg(rift_has_sqlite)]
fn open_native(path: &str) -> Result<DbHandle, String> {
    let cpath = CString::new(path).map_err(|_| "path contains NUL".to_string())?;
    let mut db: *mut std::ffi::c_void = std::ptr::null_mut();
    let rc = unsafe {
        ffi::sqlite3_open_v2(
            cpath.as_ptr(),
            &mut db,
            ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
            std::ptr::null(),
        )
    };
    if rc != ffi::SQLITE_OK {
        let msg = errmsg(db, rc);
        if !db.is_null() {
            unsafe {
                ffi::sqlite3_close(db);
            }
        }
        return Err(msg);
    }
    Ok(DbHandle { ptr: db })
}

#[cfg(not(rift_has_sqlite))]
fn open_native(_path: &str) -> Result<DbHandle, String> {
    Err("sqlite3 backend unavailable in this build".to_string())
}

#[cfg(rift_has_sqlite)]
fn bind_all(stmt: *mut std::ffi::c_void, params: &[DbParam]) -> Result<(), String> {
    for (i, p) in params.iter().enumerate() {
        let idx = (i + 1) as i32;
        let rc = unsafe {
            match p {
                DbParam::Null => ffi::sqlite3_bind_null(stmt, idx),
                DbParam::Int(v) => ffi::sqlite3_bind_int64(stmt, idx, *v),
                DbParam::Float(v) => ffi::sqlite3_bind_double(stmt, idx, *v),
                DbParam::Text(s) => {
                    ffi::sqlite3_bind_text(
                        stmt,
                        idx,
                        s.as_ptr() as *const std::ffi::c_char,
                        s.len() as i32,
                        ffi::transient(),
                    )
                }
            }
        };
        if rc != ffi::SQLITE_OK {
            return Err(format!("bind {} failed (rc {})", idx, rc));
        }
    }
    Ok(())
}

/// Prepare one statement starting at byte `offset` of `csql`;
/// returns (stmt, offset of the next statement). The CString must
/// outlive both the call and finalization of the statement
/// (sqlite copies the SQL text internally).
#[cfg(rift_has_sqlite)]
fn prepare_at(
    db: *mut std::ffi::c_void,
    csql: &CString,
    offset: usize,
) -> Result<(*mut std::ffi::c_void, usize), String> {
    let base = csql.as_ptr();
    let mut stmt: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut tail: *const std::ffi::c_char = std::ptr::null();
    let rc = unsafe {
        ffi::sqlite3_prepare_v2(
            db,
            base.add(offset),
            -1,
            &mut stmt as *mut _ as *mut *mut std::ffi::c_void,
            &mut tail,
        )
    };
    if rc != ffi::SQLITE_OK {
        return Err(errmsg(db, rc));
    }
    let next = if tail.is_null() {
        csql.as_bytes().len()
    } else {
        (tail as usize) - (base as usize)
    };
    Ok((stmt, next))
}

#[cfg(rift_has_sqlite)]
fn exec_native(db: *mut std::ffi::c_void, sql: &str, params: &[DbParam]) -> Result<u64, String> {
    let csql = CString::new(sql).map_err(|_| "sql contains NUL".to_string())?;
    let mut total: u64 = 0;
    let mut offset: usize = 0;
    let mut first = true;
    loop {
        let (stmt, next) = prepare_at(db, &csql, offset)?;
        if stmt.is_null() {
            break;
        }
        let bind_res = if first { bind_all(stmt, params) } else { Ok(()) };
        first = false;
        if let Err(e) = bind_res {
            unsafe {
                ffi::sqlite3_finalize(stmt);
            }
            return Err(e);
        }
        loop {
            let rc = unsafe { ffi::sqlite3_step(stmt) };
            if rc == ffi::SQLITE_DONE {
                break;
            }
            if rc == ffi::SQLITE_ROW {
                continue; // discard rows for exec
            }
            let msg = errmsg(db, rc);
            unsafe {
                ffi::sqlite3_finalize(stmt);
            }
            return Err(msg);
        }
        unsafe {
            ffi::sqlite3_finalize(stmt);
        }
        total += unsafe { ffi::sqlite3_changes(db) }.max(0) as u64;
        if next <= offset || next >= csql.as_bytes().len() {
            break;
        }
        offset = next;
    }
    Ok(total)
}

#[cfg(rift_has_sqlite)]
fn query_native(
    db: *mut std::ffi::c_void,
    sql: &str,
    params: &[DbParam],
) -> Result<Vec<Vec<DbParam>>, String> {
    let csql = CString::new(sql).map_err(|_| "sql contains NUL".to_string())?;
    let (stmt, _next) = prepare_at(db, &csql, 0)?;
    if stmt.is_null() {
        return Ok(Vec::new());
    }
    if let Err(e) = bind_all(stmt, params) {
        unsafe {
            ffi::sqlite3_finalize(stmt);
        }
        return Err(e);
    }
    let mut rows: Vec<Vec<DbParam>> = Vec::new();
    loop {
        let rc = unsafe { ffi::sqlite3_step(stmt) };
        if rc == ffi::SQLITE_DONE {
            break;
        }
        if rc != ffi::SQLITE_ROW {
            let msg = errmsg(db, rc);
            unsafe {
                ffi::sqlite3_finalize(stmt);
            }
            return Err(msg);
        }
        let n = unsafe { ffi::sqlite3_column_count(stmt) };
        let mut row: Vec<DbParam> = Vec::new();
        for i in 0..n {
            let t = unsafe { ffi::sqlite3_column_type(stmt, i) };
            let v = match t {
                ffi::SQLITE_INTEGER => {
                    DbParam::Int(unsafe { ffi::sqlite3_column_int64(stmt, i) })
                }
                ffi::SQLITE_FLOAT => {
                    DbParam::Float(unsafe { ffi::sqlite3_column_double(stmt, i) })
                }
                ffi::SQLITE_TEXT => {
                    let p = unsafe { ffi::sqlite3_column_text(stmt, i) };
                    let len = unsafe { ffi::sqlite3_column_bytes(stmt, i) }.max(0) as usize;
                    if p.is_null() || len == 0 {
                        DbParam::Text(String::new())
                    } else {
                        let bytes = unsafe { std::slice::from_raw_parts(p, len) };
                        DbParam::Text(String::from_utf8_lossy(bytes).into_owned())
                    }
                }
                _ => DbParam::Null,
            };
            row.push(v);
        }
        rows.push(row);
    }
    unsafe {
        ffi::sqlite3_finalize(stmt);
    }
    Ok(rows)
}

// ------------------------------------------------------------- values
pub fn value_to_param(v: &Value) -> Result<DbParam, String> {
    match v {
        Value::Enum(s) if s == "Null" => Ok(DbParam::Null),
        Value::Dict(_) => {
            let tag = match crate::val::dget_str(v, "tag") {
                Some(Value::Str(s)) => s.clone(),
                _ => return Err("bad DbVal: missing tag".to_string()),
            };
            let payload = crate::val::dget_str(v, "value").unwrap_or(Value::None);
            match tag.as_str() {
                "Int" => match payload {
                    Value::Int(i) => Ok(DbParam::Int(i as i64)),
                    other => Err(format!("DbVal.Int payload must be i64, got {}", crate::val::fmt_value(&other))),
                },
                "Float" => match payload {
                    Value::Float(f) => Ok(DbParam::Float(f)),
                    Value::Int(i) => Ok(DbParam::Float(i as f64)),
                    other => Err(format!("DbVal.Float payload must be f64, got {}", crate::val::fmt_value(&other))),
                },
                "Text" => Ok(DbParam::Text(py_str(&payload))),
                "Null" => Ok(DbParam::Null),
                other => Err(format!("bad DbVal variant '{}'", other)),
            }
        }
        other => Err(format!(
            "bad DbVal value: {}",
            crate::val::fmt_value(other)
        )),
    }
}

pub fn param_to_value(p: &DbParam) -> Value {
    match p {
        DbParam::Null => Value::Enum("Null".to_string()),
        DbParam::Int(i) => Value::dict_from_strs(vec![
            ("__type__".to_string(), Value::Str("DbVal".to_string())),
            ("tag".to_string(), Value::Str("Int".to_string())),
            ("value".to_string(), Value::Int(*i as i128)),
        ]),
        DbParam::Float(f) => Value::dict_from_strs(vec![
            ("__type__".to_string(), Value::Str("DbVal".to_string())),
            ("tag".to_string(), Value::Str("Float".to_string())),
            ("value".to_string(), Value::Float(*f)),
        ]),
        DbParam::Text(s) => Value::dict_from_strs(vec![
            ("__type__".to_string(), Value::Str("DbVal".to_string())),
            ("tag".to_string(), Value::Str("Text".to_string())),
            ("value".to_string(), Value::Str(s.clone())),
        ]),
    }
}

fn params_of(args: &[Value]) -> Result<Vec<DbParam>, String> {
    match args.get(2) {
        Some(Value::List(rc)) => {
            let mut out = Vec::new();
            for v in rc.borrow().iter() {
                out.push(value_to_param(v)?);
            }
            Ok(out)
        }
        Some(Value::None) | None => Ok(Vec::new()),
        Some(other) => Err(format!(
            "db params must be [DbVal], got {}",
            crate::val::fmt_value(other)
        )),
    }
}

fn handle_id(ctx: &mut Ctx, handle: DbHandle) -> i64 {
    ctx.next_db_id += 1;
    let id = ctx.next_db_id;
    ctx.db_handles.insert(id, handle);
    id
}

fn e904(msg: String, sym: &str) -> RiftTrap {
    RiftTrap::fallible("E904", format!("!DB {}", msg), sym)
}

// ------------------------------------------------------------- dispatch
pub fn handle(ctx: &mut Ctx, op: &str, args: &[Value], sym: &str) -> TResult<Value> {
    let arg0 = args.first().cloned().unwrap_or(Value::None);
    match op {
        "open" => {
            if cfg!(rift_no_sqlite) {
                return Err(RiftTrap::fallible(
                    "E903",
                    "capability !DB unavailable (no sqlite3 linked in this build)".to_string(),
                    sym,
                ));
            }
            let path = py_str(&arg0);
            // !FS(path) enforcement identical to fs.* (":memory:"
            // needs no disk scope); the sandbox-root normpath is
            // what sqlite opens.
            let open_path: String = if path == ":memory:" {
                path.clone()
            } else {
                let full = fs_path(ctx, &arg0)?;
                full.to_string_lossy().into_owned()
            };
            match open_native(&open_path) {
                Ok(h) => Ok(Value::Int(handle_id(ctx, h) as i128)),
                Err(e) => Err(e904(format!("open failed: {}", e), sym)),
            }
        }
        "exec" => {
            let id = py_str_handle(&arg0);
            let sql = py_str(&args.get(1).cloned().unwrap_or(Value::None));
            let params = params_of(args).map_err(|e| e904(e, sym))?;
            let h = match ctx.db_handles.get(&id) {
                Some(h) => h,
                None => return Err(e904("exec on closed/invalid handle".to_string(), sym)),
            };
            if h.is_fake() {
                return Err(e904("exec on mock handle outside DB.mock".to_string(), sym));
            }
            #[cfg(rift_has_sqlite)]
            {
                match exec_native(h.ptr, &sql, &params) {
                    Ok(n) => Ok(Value::Int(n as i128)),
                    Err(e) => Err(e904(format!("exec failed: {}", e), sym)),
                }
            }
            #[cfg(not(rift_has_sqlite))]
            {
                let _ = (h, &sql, &params);
                Err(e904("sqlite3 backend unavailable".to_string(), sym))
            }
        }
        "query" => {
            let id = py_str_handle(&arg0);
            let sql = py_str(&args.get(1).cloned().unwrap_or(Value::None));
            let params = params_of(args).map_err(|e| e904(e, sym))?;
            let h = match ctx.db_handles.get(&id) {
                Some(h) => h,
                None => return Err(e904("query on closed/invalid handle".to_string(), sym)),
            };
            if h.is_fake() {
                return Err(e904("query on mock handle outside DB.mock".to_string(), sym));
            }
            #[cfg(rift_has_sqlite)]
            {
                match query_native(h.ptr, &sql, &params) {
                    Ok(rows) => Ok(Value::list_new(
                        rows.iter()
                            .map(|r| Value::list_new(r.iter().map(param_to_value).collect()))
                            .collect(),
                    )),
                    Err(e) => Err(e904(format!("query failed: {}", e), sym)),
                }
            }
            #[cfg(not(rift_has_sqlite))]
            {
                let _ = (h, &sql, &params);
                Err(e904("sqlite3 backend unavailable".to_string(), sym))
            }
        }
        "close" => {
            let id = py_str_handle(&arg0);
            match ctx.db_handles.remove(&id) {
                Some(_) => Ok(Value::None),
                None => Err(e904("close on closed/invalid handle".to_string(), sym)),
            }
        }
        _ => Err(RiftTrap::fallible(
            "E903",
            format!("capability !DB has no operation '{}'", op),
            sym,
        )),
    }
}

fn py_str_handle(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i as i64,
        _ => crate::val::py_int(v).map(|i| i as i64).unwrap_or(i64::MIN),
    }
}

/// `DB.mock({...})` operation: open -> fake handle (no lookup),
/// exec/query -> lookup by SQL text, close -> drop fake handle.
pub fn mock_op(
    ctx: &mut Ctx,
    mock: &Rc<RefCell<MockHandler>>,
    op: &str,
    args: &[Value],
) -> TResult<Value> {
    let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::None);
    match op {
        "open" => {
            let id = handle_id(ctx, DbHandle::fake());
            Ok(Value::Int(id as i128))
        }
        "exec" => {
            let sql = py_str(&arg(1));
            let v = mock.borrow().lookup(&Value::Str(sql))?;
            Ok(match v {
                Value::Int(i) => Value::Int(i),
                _ => Value::Int(0),
            })
        }
        "query" => {
            let sql = py_str(&arg(1));
            mock.borrow().lookup(&Value::Str(sql))
        }
        "close" => {
            let id = py_str_handle(&arg(0));
            ctx.db_handles.remove(&id);
            Ok(Value::None)
        }
        _ => Err(RiftTrap::fallible(
            "E905",
            format!("mock !DB has no op '{}'", op),
            "",
        )),
    }
}
