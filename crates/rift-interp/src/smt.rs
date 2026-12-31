//! Solver interface: transcription of prove.py's `solver_available`
//! / `solve_query` (binary subprocess branch + z3-Python-package
//! branch). The package branch is replicated over the libz3 C API
//! via dlopen (same calls z3core makes: parse_smtlib2_string,
//! Solver + timeout param, model decl iteration), so sat/unsat and
//! model values match the Python path.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const TIMEOUT_MS: i64 = 2000;

pub type Model = HashMap<String, i128>;

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.is_file()
        && std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &std::path::Path) -> bool {
    // Windows: executability is by extension (see exe_candidates);
    // a plain file at a PATHEXT-suffixed name qualifies.
    p.is_file()
}

#[cfg(windows)]
fn exe_candidates(cmd: &str) -> Vec<String> {
    vec![
        cmd.to_string(),
        format!("{}.exe", cmd),
        format!("{}.bat", cmd),
        format!("{}.cmd", cmd),
        format!("{}.com", cmd),
    ]
}

#[cfg(not(windows))]
fn exe_candidates(cmd: &str) -> Vec<String> {
    vec![cmd.to_string()]
}

fn which(cmd: &str) -> Option<String> {
    if cmd.contains(std::path::is_separator) {
        let p = std::path::Path::new(cmd);
        if is_executable(p) {
            return Some(cmd.to_string());
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in exe_candidates(cmd) {
            let cand = dir.join(&name);
            if is_executable(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// `prove._find_binary`
pub fn find_binary() -> Option<String> {
    which("z3").or_else(|| which("bitwuzla")).or_else(|| which("cvc5"))
}

// ------------------------------------------------------------ model parsing

/// `prove._parse_smt_value` -> i128 (raw unsigned for bitvectors).
pub fn parse_smt_value(tok: &str) -> Option<i128> {
    let mut t = tok.trim().to_string();
    let digit_start = t.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
    if t.starts_with("#x") || t.starts_with("#b") || digit_start {
        t = t.trim_end_matches(')').to_string();
    }
    if let Some(hex) = t.strip_prefix("#x") {
        return i128::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = t.strip_prefix("#b") {
        return i128::from_str_radix(bin, 2).ok();
    }
    if let Some(inner) = t.strip_prefix("(_ bv") {
        let num = inner.split_whitespace().next()?;
        let num = num.trim_end_matches(')');
        let v: i128 = num.parse().ok()?;
        return Some(v & ((1i128 << 64) - 1));
    }
    if let Some(rest) = t.strip_prefix("(- ") {
        let n: i128 = rest.trim_end_matches(')').trim().parse().ok()?;
        return Some(-n);
    }
    // Python int(tok): sign/underscores tolerated
    let cleaned: String = t.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<i128>().ok()
}

/// `prove._model_pairs`
pub fn model_pairs(text: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    loop {
        let j = match text[i..].find("(define-fun") {
            Some(k) => i + k,
            None => break,
        };
        let mut s = &text[j + "(define-fun".len()..];
        // regex \s+(\S+)\s+
        let skipped = s.len() - s.trim_start().len();
        if skipped == 0 {
            break;
        }
        s = &s[skipped..];
        let name_len = s.find(|c: char| c.is_whitespace()).unwrap_or(s.len());
        if name_len == s.len() {
            break;
        }
        let name = s[..name_len].to_string();
        s = &s[name_len..];
        let skipped2 = s.len() - s.trim_start().len();
        if skipped2 == 0 {
            break;
        }
        s = &s[skipped2..];
        let (_args, s1) = take_balanced(s);
        let s1 = s1.trim_start();
        let (_sort, s2) = take_balanced(s1);
        let s2 = s2.trim_start();
        let (val, s3) = take_balanced(s2);
        out.insert(name, val);
        let consumed = text.len() - s3.len();
        if consumed <= i {
            break;
        }
        i = consumed;
        let _ = bytes;
    }
    out
}

fn take_balanced(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix('(') {
        let mut depth = 1i32;
        let mut last = 0usize;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        last = idx + ch.len_utf8();
                        break;
                    }
                }
                _ => {}
            }
            last = idx + ch.len_utf8();
        }
        if depth == 0 {
            return (s[..1 + last].to_string(), &s[1 + last..]);
        }
        return (s.to_string(), "");
    }
    match s.find(|c: char| c.is_whitespace()) {
        Some(p) => (s[..p].to_string(), &s[p..]),
        None => (s.to_string(), ""),
    }
}

// ------------------------------------------------------------ binary branch

fn solve_query_binary(binary: &str, text: &str, timeout_ms: i64) -> (String, Option<Model>) {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let mut child = match Command::new(binary)
        .args(["-smt2", "-in"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return ("unknown".to_string(), None),
    };
    let input = format!("{}\n(get-model)\n", text);
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
        let _ = stdin.flush();
    });
    let mut so_pipe = child.stdout.take().unwrap();
    let mut se_pipe = child.stderr.take().unwrap();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = so_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = se_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline_secs = (timeout_ms / 1000 + 4).max(6);
    let deadline = Instant::now() + Duration::from_secs(deadline_secs as u64);
    let status = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break false,
        }
    };
    let _ = child.wait();
    let _ = writer.join();
    let so = stdout_thread.join().unwrap_or_default();
    let se = stderr_thread.join().unwrap_or_default();
    if !status {
        return ("unknown".to_string(), None);
    }
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&so),
        String::from_utf8_lossy(&se)
    );
    let first = out.trim().lines().next().unwrap_or("").to_string();
    if first.starts_with("unsat") {
        return ("proved".to_string(), None);
    }
    if first.starts_with("sat") {
        let mut model: Model = HashMap::new();
        for (name, val) in model_pairs(&out) {
            if let Some(v) = parse_smt_value(&val) {
                model.insert(name, v);
            }
        }
        return ("refuted".to_string(), Some(model));
    }
    ("unknown".to_string(), None)
}

// ------------------------------------------------------------ libz3 FFI branch

#[cfg(unix)]
extern "C" {
    fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// Non-unix: the MSVC CRT has no dlopen/dlsym (link.exe LNK2019).
/// Null-handle stubs make the libz3 FFI branch degrade to
/// "unknown" exactly as a missing library does; the solver-binary
/// subprocess branch in solve_query is unaffected.
#[cfg(not(unix))]
unsafe fn dlopen(_filename: *const c_char, _flag: i32) -> *mut c_void {
    std::ptr::null_mut()
}

#[cfg(not(unix))]
unsafe fn dlsym(_handle: *mut c_void, _symbol: *const c_char) -> *mut c_void {
    std::ptr::null_mut()
}

type Z3Config = *mut c_void;
type Z3Context = *mut c_void;
type Z3Solver = *mut c_void;
type Z3Params = *mut c_void;
type Z3Ast = *mut c_void;
type Z3AstVector = *mut c_void;
type Z3Model = *mut c_void;
type Z3FuncDecl = *mut c_void;
type Z3Symbol = *mut c_void;
type Z3String = *const c_char;

#[allow(non_camel_case_types)]
type z3_error_handler = extern "C" fn(Z3Context, i32);

thread_local! {
    static Z3_ERR: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

extern "C" fn err_handler(_ctx: Z3Context, code: i32) {
    Z3_ERR.with(|c| c.set(code));
}

struct LibZ3 {
    mk_config: unsafe extern "C" fn() -> Z3Config,
    del_config: unsafe extern "C" fn(Z3Config),
    mk_context: unsafe extern "C" fn(Z3Config) -> Z3Context,
    ast_vector_inc_ref: unsafe extern "C" fn(Z3Context, Z3AstVector),
    ast_vector_dec_ref: unsafe extern "C" fn(Z3Context, Z3AstVector),
    solver_inc_ref: unsafe extern "C" fn(Z3Context, Z3Solver),
    solver_dec_ref: unsafe extern "C" fn(Z3Context, Z3Solver),
    params_inc_ref: unsafe extern "C" fn(Z3Context, Z3Params),
    params_dec_ref: unsafe extern "C" fn(Z3Context, Z3Params),
    model_inc_ref: unsafe extern "C" fn(Z3Context, Z3Model),
    model_dec_ref: unsafe extern "C" fn(Z3Context, Z3Model),
    del_context: unsafe extern "C" fn(Z3Context),
    set_error_handler: unsafe extern "C" fn(Z3Context, z3_error_handler),
    parse_smtlib2_string: unsafe extern "C" fn(
        Z3Context,
        Z3String,
        u32,
        *const Z3Symbol,
        *const c_void,
        u32,
        *const Z3Symbol,
        *const Z3FuncDecl,
    ) -> Z3AstVector,
    ast_vector_size: unsafe extern "C" fn(Z3Context, Z3AstVector) -> u32,
    ast_vector_get: unsafe extern "C" fn(Z3Context, Z3AstVector, u32) -> Z3Ast,
    mk_solver: unsafe extern "C" fn(Z3Context) -> Z3Solver,
    mk_params: unsafe extern "C" fn(Z3Context) -> Z3Params,
    mk_string_symbol: unsafe extern "C" fn(Z3Context, Z3String) -> Z3Symbol,
    params_set_uint: unsafe extern "C" fn(Z3Context, Z3Params, Z3Symbol, u32),
    solver_set_params: unsafe extern "C" fn(Z3Context, Z3Solver, Z3Params),
    solver_assert: unsafe extern "C" fn(Z3Context, Z3Solver, Z3Ast),
    solver_check: unsafe extern "C" fn(Z3Context, Z3Solver) -> i32,
    solver_get_model: unsafe extern "C" fn(Z3Context, Z3Solver) -> Z3Model,
    model_get_num_consts: unsafe extern "C" fn(Z3Context, Z3Model) -> u32,
    model_get_const_decl: unsafe extern "C" fn(Z3Context, Z3Model, u32) -> Z3FuncDecl,
    get_decl_name: unsafe extern "C" fn(Z3Context, Z3FuncDecl) -> Z3Symbol,
    get_symbol_string: unsafe extern "C" fn(Z3Context, Z3Symbol) -> Z3String,
    model_get_const_interp:
        unsafe extern "C" fn(Z3Context, Z3Model, Z3FuncDecl) -> Z3Ast,
    get_sort: unsafe extern "C" fn(Z3Context, Z3Ast) -> *mut c_void,
    get_sort_kind: unsafe extern "C" fn(Z3Context, *mut c_void) -> i32,
    get_numeral_uint64: unsafe extern "C" fn(Z3Context, Z3Ast, *mut u64) -> i32,
    get_numeral_int64: unsafe extern "C" fn(Z3Context, Z3Ast, *mut i64) -> i32,
    get_numeral_string: unsafe extern "C" fn(Z3Context, Z3Ast) -> Z3String,
    get_bool_value: unsafe extern "C" fn(Z3Context, Z3Ast) -> i32,
    model_eval:
        unsafe extern "C" fn(Z3Context, Z3Model, Z3Ast, i32, *mut Z3Ast) -> i32,
    get_ast_kind: unsafe extern "C" fn(Z3Context, Z3Ast) -> i32,
    get_app_decl: unsafe extern "C" fn(Z3Context, Z3Ast) -> Z3FuncDecl,
    get_decl_kind: unsafe extern "C" fn(Z3Context, Z3FuncDecl) -> i32,
    get_app_num_args: unsafe extern "C" fn(Z3Context, Z3Ast) -> u32,
    get_app_arg: unsafe extern "C" fn(Z3Context, Z3Ast, u32) -> Z3Ast,
}

fn sym(handle: *mut c_void, name: &str) -> *mut c_void {
    let cname = CString::new(name).unwrap();
    unsafe { dlsym(handle, cname.as_ptr()) }
}

macro_rules! fnsym {
    ($handle:expr, $name:literal, $ty:ty) => {{
        let p = sym($handle, $name);
        if p.is_null() {
            return None;
        }
        unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
    }};
}

const RTLD_NOW: i32 = 2;

fn load_lib(path: &str) -> Option<LibZ3> {
    let cpath = CString::new(path).ok()?;
    let handle = unsafe { dlopen(cpath.as_ptr(), RTLD_NOW) };
    if handle.is_null() {
        return None;
    }
    Some(LibZ3 {
        mk_config: fnsym!(handle, "Z3_mk_config", unsafe extern "C" fn() -> Z3Config),
        del_config: fnsym!(handle, "Z3_del_config", unsafe extern "C" fn(Z3Config)),
        mk_context: fnsym!(handle, "Z3_mk_context_rc", unsafe extern "C" fn(Z3Config) -> Z3Context),
        ast_vector_inc_ref: fnsym!(handle, "Z3_ast_vector_inc_ref", unsafe extern "C" fn(Z3Context, Z3AstVector)),
        ast_vector_dec_ref: fnsym!(handle, "Z3_ast_vector_dec_ref", unsafe extern "C" fn(Z3Context, Z3AstVector)),
        solver_inc_ref: fnsym!(handle, "Z3_solver_inc_ref", unsafe extern "C" fn(Z3Context, Z3Solver)),
        solver_dec_ref: fnsym!(handle, "Z3_solver_dec_ref", unsafe extern "C" fn(Z3Context, Z3Solver)),
        params_inc_ref: fnsym!(handle, "Z3_params_inc_ref", unsafe extern "C" fn(Z3Context, Z3Params)),
        params_dec_ref: fnsym!(handle, "Z3_params_dec_ref", unsafe extern "C" fn(Z3Context, Z3Params)),
        model_inc_ref: fnsym!(handle, "Z3_model_inc_ref", unsafe extern "C" fn(Z3Context, Z3Model)),
        model_dec_ref: fnsym!(handle, "Z3_model_dec_ref", unsafe extern "C" fn(Z3Context, Z3Model)),
        del_context: fnsym!(handle, "Z3_del_context", unsafe extern "C" fn(Z3Context)),
        set_error_handler: fnsym!(
            handle,
            "Z3_set_error_handler",
            unsafe extern "C" fn(Z3Context, z3_error_handler)
        ),
        parse_smtlib2_string: fnsym!(
            handle,
            "Z3_parse_smtlib2_string",
            unsafe extern "C" fn(
                Z3Context,
                Z3String,
                u32,
                *const Z3Symbol,
                *const c_void,
                u32,
                *const Z3Symbol,
                *const Z3FuncDecl
            ) -> Z3AstVector
        ),
        ast_vector_size: fnsym!(
            handle,
            "Z3_ast_vector_size",
            unsafe extern "C" fn(Z3Context, Z3AstVector) -> u32
        ),
        ast_vector_get: fnsym!(
            handle,
            "Z3_ast_vector_get",
            unsafe extern "C" fn(Z3Context, Z3AstVector, u32) -> Z3Ast
        ),
        mk_solver: fnsym!(handle, "Z3_mk_solver", unsafe extern "C" fn(Z3Context) -> Z3Solver),
        mk_params: fnsym!(handle, "Z3_mk_params", unsafe extern "C" fn(Z3Context) -> Z3Params),
        mk_string_symbol: fnsym!(
            handle,
            "Z3_mk_string_symbol",
            unsafe extern "C" fn(Z3Context, Z3String) -> Z3Symbol
        ),
        params_set_uint: fnsym!(
            handle,
            "Z3_params_set_uint",
            unsafe extern "C" fn(Z3Context, Z3Params, Z3Symbol, u32)
        ),
        solver_set_params: fnsym!(
            handle,
            "Z3_solver_set_params",
            unsafe extern "C" fn(Z3Context, Z3Solver, Z3Params)
        ),
        solver_assert: fnsym!(
            handle,
            "Z3_solver_assert",
            unsafe extern "C" fn(Z3Context, Z3Solver, Z3Ast)
        ),
        solver_check: fnsym!(
            handle,
            "Z3_solver_check",
            unsafe extern "C" fn(Z3Context, Z3Solver) -> i32
        ),
        solver_get_model: fnsym!(
            handle,
            "Z3_solver_get_model",
            unsafe extern "C" fn(Z3Context, Z3Solver) -> Z3Model
        ),
        model_get_num_consts: fnsym!(
            handle,
            "Z3_model_get_num_consts",
            unsafe extern "C" fn(Z3Context, Z3Model) -> u32
        ),
        model_get_const_decl: fnsym!(
            handle,
            "Z3_model_get_const_decl",
            unsafe extern "C" fn(Z3Context, Z3Model, u32) -> Z3FuncDecl
        ),
        get_decl_name: fnsym!(
            handle,
            "Z3_get_decl_name",
            unsafe extern "C" fn(Z3Context, Z3FuncDecl) -> Z3Symbol
        ),
        get_symbol_string: fnsym!(
            handle,
            "Z3_get_symbol_string",
            unsafe extern "C" fn(Z3Context, Z3Symbol) -> Z3String
        ),
        model_get_const_interp: fnsym!(
            handle,
            "Z3_model_get_const_interp",
            unsafe extern "C" fn(Z3Context, Z3Model, Z3FuncDecl) -> Z3Ast
        ),
        get_sort: fnsym!(
            handle,
            "Z3_get_sort",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> *mut c_void
        ),
        get_sort_kind: fnsym!(
            handle,
            "Z3_get_sort_kind",
            unsafe extern "C" fn(Z3Context, *mut c_void) -> i32
        ),
        get_numeral_uint64: fnsym!(
            handle,
            "Z3_get_numeral_uint64",
            unsafe extern "C" fn(Z3Context, Z3Ast, *mut u64) -> i32
        ),
        get_numeral_int64: fnsym!(
            handle,
            "Z3_get_numeral_int64",
            unsafe extern "C" fn(Z3Context, Z3Ast, *mut i64) -> i32
        ),
        get_numeral_string: fnsym!(
            handle,
            "Z3_get_numeral_string",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> Z3String
        ),
        get_bool_value: fnsym!(
            handle,
            "Z3_get_bool_value",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> i32
        ),
        model_eval: fnsym!(
            handle,
            "Z3_model_eval",
            unsafe extern "C" fn(Z3Context, Z3Model, Z3Ast, i32, *mut Z3Ast) -> i32
        ),
        get_ast_kind: fnsym!(
            handle,
            "Z3_get_ast_kind",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> i32
        ),
        get_app_decl: fnsym!(
            handle,
            "Z3_get_app_decl",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> Z3FuncDecl
        ),
        get_decl_kind: fnsym!(
            handle,
            "Z3_get_decl_kind",
            unsafe extern "C" fn(Z3Context, Z3FuncDecl) -> i32
        ),
        get_app_num_args: fnsym!(
            handle,
            "Z3_get_app_num_args",
            unsafe extern "C" fn(Z3Context, Z3Ast) -> u32
        ),
        get_app_arg: fnsym!(
            handle,
            "Z3_get_app_arg",
            unsafe extern "C" fn(Z3Context, Z3Ast, u32) -> Z3Ast
        ),
    })
}

/// Locate libz3 the way the Python package branch would find it:
/// importable `z3` package -> its bundled lib; else system names.
fn locate_libz3() -> Option<String> {
    static CACHE: OnceLock<Option<String>> = OnceLock::new();
    CACHE
        .get_or_init(locate_libz3_inner)
        .clone()
}

fn locate_libz3_inner() -> Option<String> {
    // python3 -c "import z3,os;print(os.path.dirname(os.path.abspath(z3.__file__)))" 
    if let Some(py) = which("python3") {
        let out = std::process::Command::new(&py)
            .args([
                "-c",
                "import z3,os;print(os.path.dirname(os.path.abspath(z3.__file__)))",
            ])
            .stdin(std::process::Stdio::null())
            .output();
        if let Ok(out) = out {
            if out.status.success() {
                let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !dir.is_empty() {
                    let libdir = std::path::Path::new(&dir).join("lib");
                    // z3core prefers versioned names, then libz3.so
                    let mut names: Vec<String> = Vec::new();
                    if let Ok(rd) = std::fs::read_dir(&libdir) {
                        for e in rd.flatten() {
                            let n = e.file_name().to_string_lossy().into_owned();
                            if n.starts_with("libz3.so") {
                                names.push(n);
                            }
                        }
                    }
                    names.sort_by(|a, b| {
                        let av = a != "libz3.so";
                        let bv = b != "libz3.so";
                        bv.cmp(&av).then(a.cmp(b))
                    });
                    for n in names {
                        let p = libdir.join(&n);
                        if p.is_file() {
                            return Some(p.to_string_lossy().into_owned());
                        }
                    }
                    for cand in ["lib/libz3.so", "libz3.so"] {
                        let p = std::path::Path::new(&dir).join(cand);
                        if p.is_file() {
                            return Some(p.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    }
    // No system-libz3 fallback: availability must mirror the
    // Python reference exactly (solver binary, or the z3 Python
    // package's bundled lib found above). Probing a system
    // libz3.so made the Rust engine prove queries the Python
    // engine reports solver-missing on the same machine
    // (observed on GitHub ubuntu runners, which ship libz3.so),
    // breaking byte-identical agent JSON between engines.
    None
}

const Z3_INT_SORT: i32 = 2;
const Z3_BV_SORT: i32 = 4;
const Z3_BOOL_SORT: i32 = 1;

fn solve_query_z3_package(lib_path: &str, text: &str, timeout_ms: i64) -> (String, Option<Model>) {
    let lib = match load_lib(lib_path) {
        Some(l) => l,
        None => return ("unknown".to_string(), None),
    };
    // Filter lines exactly like solve_query's package branch.
    let mut kept: Vec<&str> = Vec::new();
    for ln in text.split('\n') {
        let s = ln.trim();
        if s.starts_with("(set-logic")
            || s.starts_with("(set-option")
            || s.starts_with("(check-sat")
            || s.starts_with("(get-model")
        {
            continue;
        }
        kept.push(ln);
    }
    let script = kept.join("\n");
    let cscript = match CString::new(script) {
        Ok(c) => c,
        Err(_) => return ("unknown".to_string(), None),
    };
    unsafe {
        Z3_ERR.with(|c| c.set(0));
        let cfg = (lib.mk_config)();
        if cfg.is_null() {
            return ("unknown".to_string(), None);
        }
        let ctx = (lib.mk_context)(cfg);
        (lib.del_config)(cfg);
        if ctx.is_null() {
            return ("unknown".to_string(), None);
        }
        // Install a recording error handler (the default handler would
        // exit the process on bad input; the Python binding similarly
        // installs one that raises). Errors surface as NULL + code.
        (lib.set_error_handler)(ctx, err_handler);
        let cleanup = |ctx: Z3Context, solver: Z3Solver, params: Z3Params, vec: Z3AstVector, model: Z3Model| {
            if !model.is_null() { (lib.model_dec_ref)(ctx, model); }
            if !params.is_null() { (lib.params_dec_ref)(ctx, params); }
            if !solver.is_null() { (lib.solver_dec_ref)(ctx, solver); }
            if !vec.is_null() { (lib.ast_vector_dec_ref)(ctx, vec); }
            (lib.del_context)(ctx);
        };
        let vec = (lib.parse_smtlib2_string)(
            ctx,
            cscript.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        );
        if !vec.is_null() {
            (lib.ast_vector_inc_ref)(ctx, vec);
        }
        let err = Z3_ERR.with(|c| c.get());
        if vec.is_null() || err != 0 {
            cleanup(ctx, std::ptr::null_mut(), std::ptr::null_mut(), vec, std::ptr::null_mut());
            return ("unknown".to_string(), None);
        }
        let solver = (lib.mk_solver)(ctx);
        if !solver.is_null() {
            (lib.solver_inc_ref)(ctx, solver);
        }
        if solver.is_null() {
            cleanup(ctx, solver, std::ptr::null_mut(), vec, std::ptr::null_mut());
            return ("unknown".to_string(), None);
        }
        let params = (lib.mk_params)(ctx);
        if !params.is_null() {
            (lib.params_inc_ref)(ctx, params);
        }
        let tname = (lib.mk_string_symbol)(ctx, b"timeout\0".as_ptr() as *const c_char);
        (lib.params_set_uint)(ctx, params, tname, timeout_ms.max(0) as u32);
        (lib.solver_set_params)(ctx, solver, params);
        let n = (lib.ast_vector_size)(ctx, vec);
        for i in 0..n {
            let ast = (lib.ast_vector_get)(ctx, vec, i);
            if !ast.is_null() {
                (lib.solver_assert)(ctx, solver, ast);
            }
        }
        let err = Z3_ERR.with(|c| c.get());
        if err != 0 {
            cleanup(ctx, solver, params, vec, std::ptr::null_mut());
            return ("unknown".to_string(), None);
        }
        let r = (lib.solver_check)(ctx, solver);
        if r == -1 {
            cleanup(ctx, solver, params, vec, std::ptr::null_mut());
            return ("proved".to_string(), None);
        }
        if r != 1 {
            cleanup(ctx, solver, params, vec, std::ptr::null_mut());
            return ("unknown".to_string(), None);
        }
        // sat: extract model like z3py m.decls() iteration
        let model_ast = (lib.solver_get_model)(ctx, solver);
        if !model_ast.is_null() {
            (lib.model_inc_ref)(ctx, model_ast);
        }
        let mut model: Model = HashMap::new();
        if !model_ast.is_null() {
            let num = (lib.model_get_num_consts)(ctx, model_ast);
            {
                for i in 0..num {
                    let decl = (lib.model_get_const_decl)(ctx, model_ast, i);
                    if decl.is_null() {
                        continue;
                    }
                    let sym = (lib.get_decl_name)(ctx, decl);
                    let name_ptr = (lib.get_symbol_string)(ctx, sym);
                    if name_ptr.is_null() {
                        continue;
                    }
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
                    let val = (lib.model_get_const_interp)(ctx, model_ast, decl);
                    if val.is_null() {
                        continue;
                    }
                    let sort = (lib.get_sort)(ctx, val);
                    let kind = (lib.get_sort_kind)(ctx, sort);
                    if kind == Z3_BV_SORT {
                        let mut u: u64 = 0;
                        if (lib.get_numeral_uint64)(ctx, val, &mut u) != 0 {
                            model.insert(name, u as i128);
                            continue;
                        }
                        let sp = (lib.get_numeral_string)(ctx, val);
                        if !sp.is_null() {
                            let s = std::ffi::CStr::from_ptr(sp).to_string_lossy();
                            if let Ok(v) = s.trim().parse::<i128>() {
                                model.insert(name, v & ((1i128 << 64) - 1));
                            }
                        }
                    } else if kind == Z3_INT_SORT {
                        let mut v: i64 = 0;
                        if (lib.get_numeral_int64)(ctx, val, &mut v) != 0 {
                            model.insert(name, v as i128);
                            continue;
                        }
                        let sp = (lib.get_numeral_string)(ctx, val);
                        if !sp.is_null() {
                            let s = std::ffi::CStr::from_ptr(sp).to_string_lossy();
                            if let Ok(v) = s.trim().parse::<i128>() {
                                model.insert(name, v);
                            }
                        }
                    } else if kind == Z3_BOOL_SORT {
                        let bv = (lib.get_bool_value)(ctx, val);
                        if bv == 1 {
                            model.insert(name, 1);
                        } else if bv == -1 {
                            model.insert(name, 0);
                        }
                    }
                }
            }
        }
        if !model_ast.is_null() {
            // Harvest consts from the assertions and complete any
            // the model left unassigned (unconstrained vars have
            // no const interp); mirrors the Python z3-module path.
            fn harvest(
                lib: &LibZ3,
                ctx: Z3Context,
                ast: Z3Ast,
                out: &mut Vec<(String, Z3Ast)>,
            ) {
                unsafe {
                    if ast.is_null() || (lib.get_ast_kind)(ctx, ast) != 1 {
                        return;
                    }
                    let decl = (lib.get_app_decl)(ctx, ast);
                    // NOTE: do not gate on Z3_get_decl_kind == 0:
                    // recent libz3 renumbered Z3_OP_UNINTERPRETED
                    // (49167 in z3 4.15). A 0-arg app that is not
                    // true/false is a declared const.
                    if !decl.is_null() && (lib.get_app_num_args)(ctx, ast) == 0
                    {
                        let sym = (lib.get_decl_name)(ctx, decl);
                        let np = (lib.get_symbol_string)(ctx, sym);
                        if !np.is_null() {
                            let name = std::ffi::CStr::from_ptr(np)
                                .to_string_lossy()
                                .into_owned();
                            if name != "true" && name != "false"
                                && !out.iter().any(|(n, _)| n == &name)
                            {
                                out.push((name, ast));
                            }
                            return;
                        }
                    }
                    let n = (lib.get_app_num_args)(ctx, ast);
                    for i in 0..n {
                        let child = (lib.get_app_arg)(ctx, ast, i);
                        harvest(lib, ctx, child, out);
                    }
                }
            }
            let mut consts: Vec<(String, Z3Ast)> = Vec::new();
            let nv = (lib.ast_vector_size)(ctx, vec);
            for i in 0..nv {
                let a = (lib.ast_vector_get)(ctx, vec, i);
                harvest(&lib, ctx, a, &mut consts);
            }
            for (name, ast) in &consts {
                if model.contains_key(name) {
                    continue;
                }
                let mut val: Z3Ast = std::ptr::null_mut();
                if (lib.model_eval)(ctx, model_ast, *ast, 1, &mut val) != 0
                    && !val.is_null()
                {
                    let sort = (lib.get_sort)(ctx, val);
                    let kind = (lib.get_sort_kind)(ctx, sort);
                    if kind == Z3_BV_SORT {
                        let mut u: u64 = 0;
                        if (lib.get_numeral_uint64)(ctx, val, &mut u) != 0 {
                            model.insert(name.clone(), u as i128);
                        }
                    } else if kind == Z3_INT_SORT {
                        let mut v: i64 = 0;
                        if (lib.get_numeral_int64)(ctx, val, &mut v) != 0 {
                            model.insert(name.clone(), v as i128);
                        }
                    } else if kind == Z3_BOOL_SORT {
                        let bv = (lib.get_bool_value)(ctx, val);
                        if bv == 1 {
                            model.insert(name.clone(), 1);
                        } else if bv == -1 {
                            model.insert(name.clone(), 0);
                        }
                    }
                }
            }
        }
        cleanup(ctx, solver, params, vec, model_ast);
        ("refuted".to_string(), Some(model))
    }
}

// ------------------------------------------------------------ entry points

/// `prove.solver_available`
/// The dlopen'd libz3 FFI branch cannot run inside a
/// `+crt-static` binary (the shipped `rift`): dlopen'ing a
/// dynamically-linked libz3 into a static binary loads a second
/// libc copy and corrupts the heap (process segfault, observed
/// in the wild). Static builds therefore use the solver
/// *binary* only (and report solver-missing without one —
/// rc=3, never a segfault). Dynamic builds keep the FFI branch.
const FFI_OK: bool = !cfg!(target_env = "musl") && !cfg!(target_feature = "crt-static");

pub fn solver_available() -> bool {
    if find_binary().is_some() {
        return true;
    }
    FFI_OK && locate_libz3().is_some()
}

/// `prove.solve_query`
pub fn solve_query(text: &str, timeout_ms: i64) -> (String, Option<Model>) {
    // Test/CI seam (mirrors Python `prove.solve_query`): force the
    // SMT-unknown path so the Tier-1 fuzz fallback is exercisable
    // end-to-end without a pathological query.
    if std::env::var_os("RIFT_FORCE_SMT_UNKNOWN").is_some() {
        return ("unknown".to_string(), None);
    }
    if let Some(binary) = find_binary() {
        return solve_query_binary(&binary, text, timeout_ms);
    }
    if !FFI_OK {
        return ("solver-missing".to_string(), None);
    }
    match locate_libz3() {
        Some(path) => {
            solve_query_z3_package(&path, text, timeout_ms)
        }
        None => ("solver-missing".to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solve_smoke() {
        if !solver_available() {
            return;
        }
        let (st, _) = solve_query(
            "(set-logic QF_LIA)\n(declare-const x Int)\n(assert (> x 5))\n(assert (< x 3))\n(check-sat)\n",
            TIMEOUT_MS,
        );
        assert_eq!(st, "proved");
        let (st2, model) = solve_query(
            "(set-logic QF_LIA)\n(declare-const x Int)\n(assert (> x 5))\n(check-sat)\n",
            TIMEOUT_MS,
        );
        assert_eq!(st2, "refuted");
        let m = model.expect("model");
        assert!(m.get("x").map(|v| *v > 5).unwrap_or(false), "model x>5: {:?}", m);
        // bv mode
        let (st3, model3) = solve_query(
            "(set-logic QF_BV)\n(declare-const y (_ BitVec 64))\n(assert (bvugt y (_ bv10 64)))\n(check-sat)\n",
            TIMEOUT_MS,
        );
        assert_eq!(st3, "refuted");
        let m3 = model3.expect("bv model");
        assert!(m3.get("y").map(|v| *v > 10).unwrap_or(false), "model y>10: {:?}", m3);
    }

    #[test]
    fn model_parse() {
        assert_eq!(parse_smt_value("#x2a"), Some(42));
        assert_eq!(parse_smt_value("#b101"), Some(5));
        assert_eq!(parse_smt_value("(_ bv7 64)"), Some(7));
        assert_eq!(parse_smt_value("(- 5)"), Some(-5));
        assert_eq!(parse_smt_value("-12"), Some(-12));
        assert_eq!(parse_smt_value("17"), Some(17));
        let text = "(define-fun x () Int\n  5)\n(define-fun y () (_ BitVec 64)\n  #x0000000000000003)\n";
        let pairs = model_pairs(text);
        // Python take() returns the raw token "5)" (paren stripped
        // later by _parse_smt_value's rstrip).
        assert_eq!(pairs.get("x").map(|s| s.as_str()), Some("5)"));
        assert_eq!(parse_smt_value("5)"), Some(5));
        assert_eq!(pairs.get("y").map(|s| s.as_str()), Some("#x0000000000000003)"));
    }
}
