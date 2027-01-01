//! RIFT RIR -> C code generation: byte-parity port of
//! `src/rift/cgen.py` (docs/rust-port.md M4c).
//!
//! `generate_c` emits the same single C source the Python emitter
//! produces from the same lowered RIR (runtime blob + struct
//! descriptors + per-function Val* implementations + scalar
//! fast-path helpers + `main`), including the same `E300`
//! unsupported-construct errors. `compile_c` mirrors the Python
//! gcc/zig-cc invocation (writes `<out>.c`, subprocess compile).

pub mod ffi;
pub mod gen;
pub mod inst;
pub mod par;
pub mod runtime;
pub mod scalar;

use std::collections::{HashMap, HashSet};
use std::fmt;

use rift_core::json::Json;
use rift_core::types::Prog;
use rift_rir::RirFn;

use scalar::ScalarMeta;

/// Python `CodegenError` — `str(e)` is the message.
#[derive(Debug, Clone)]
pub struct CodegenError(pub String);

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CodegenError {}

pub type CResult<T> = Result<T, CodegenError>;

/// `cgen.sanitize`: replace every char outside `[A-Za-z0-9_]` with `_`.
pub fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `cgen._sy`
pub fn sy(qname: &str) -> String {
    format!("fn_{}", sanitize(qname))
}

/// `cgen._c_str`: `json.dumps(s, ensure_ascii=False)`.
pub fn c_str(s: &str) -> String {
    Json::Str(s.to_string()).dumps(false)
}

/// `_c_str` over an arbitrary JSON value (e.g. a possibly-None
/// `poller` field): dumps(ensure_ascii=False) of the value.
pub fn c_str_json(v: &Json) -> String {
    v.dumps(false)
}

// ------------------------------------------------------------- inst access

pub fn ig<'a>(inst: &'a Json, key: &str) -> Option<&'a Json> {
    inst.get(key)
}

pub fn istr<'a>(inst: &'a Json, key: &str) -> Option<&'a str> {
    match ig(inst, key) {
        Some(Json::Str(s)) => Some(s),
        _ => None,
    }
}

/// Integer field (Python `inst[key]` / `inst.get(key)` with int
/// values); panics on malformed RIR exactly where Python would
/// raise TypeError/KeyError on well-formed input invariants.
pub fn ii(inst: &Json, key: &str) -> i64 {
    match ig(inst, key) {
        Some(Json::Int(v)) => *v as i64,
        _ => panic!("cgen: inst field '{}' is not an int: {:?}", key, ig(inst, key)),
    }
}

pub fn ii_opt(inst: &Json, key: &str) -> Option<i64> {
    match ig(inst, key) {
        Some(Json::Int(v)) => Some(*v as i64),
        _ => None,
    }
}

pub fn iarr<'a>(inst: &'a Json, key: &str) -> &'a [Json] {
    match ig(inst, key) {
        Some(Json::Array(a)) => a,
        _ => &[],
    }
}

/// Term kind with Python's `blk.get("term") or {"kind": "ret",
/// "val": None}` defaulting (missing / null / empty-object term).
pub fn term_kind(term: &Json) -> &str {
    match term {
        Json::Object(p) if !p.is_empty() => match term.get("kind") {
            Some(Json::Str(s)) => s.as_str(),
            _ => "ret",
        },
        _ => "ret",
    }
}

pub fn term_get<'a>(term: &'a Json, key: &str) -> Option<&'a Json> {
    match term {
        Json::Object(p) if !p.is_empty() => term.get(key),
        _ => None,
    }
}

// ------------------------------------------------------------------- CGen

pub struct CGen<'a> {
    pub prog: &'a Prog,
    pub fns: &'a [(String, RirFn)],
    pub fn_index: HashMap<String, usize>,
    pub threaded: bool,
    pub release: bool,
    pub proven: HashSet<String>,
    pub total_fns: HashSet<String>,
    pub errors: Vec<String>,
    pub structs_c: String,
    pub scalar: HashMap<String, ScalarMeta>,
    pub consts: HashMap<i64, Json>,
    pub lambda_caps: HashMap<String, Vec<String>>,
    pub lambda_ids: HashMap<String, i64>,
    /// v0.5 feature detection over the RIR (std/proc, std/regex,
    /// std/db usage) — gates the extra C runtime sections so
    /// battery-free programs emit byte-identical C to v0.4.
    pub uses_proc: bool,
    pub uses_regex: bool,
    pub uses_db: bool,
    /// Set by `compute_scalar` when any scalar-path fn uses an
    /// unboxed `~[T]` list kind — gates `RUNTIME_UL_C`.
    pub uses_ul: bool,
    /// Baked `!Proc` grant for native binaries: None = deny,
    /// Some([]) = allow all, Some(list) = binary allowlist.
    pub proc_allow: Option<Vec<String>>,
}

impl<'a> CGen<'a> {
    pub fn new(
        prog: &'a Prog,
        fns: &'a [(String, RirFn)],
        threaded: bool,
        release: bool,
        proven: &HashSet<String>,
        total_fns: &HashSet<String>,
    ) -> CGen<'a> {
        let mut fn_index = HashMap::new();
        for (i, (k, _)) in fns.iter().enumerate() {
            fn_index.insert(k.clone(), i);
        }
        let mut cg = CGen {
            prog,
            fns,
            fn_index,
            threaded,
            release,
            proven: proven.clone(),
            total_fns: total_fns.clone(),
            errors: Vec::new(),
            structs_c: String::new(),
            scalar: HashMap::new(),
            consts: HashMap::new(),
            lambda_caps: HashMap::new(),
            lambda_ids: HashMap::new(),
            uses_proc: false,
            uses_regex: false,
            uses_db: false,
            uses_ul: false,
            proc_allow: None,
        };
        let (up, ur, ud) = scan_v05_features(fns);
        cg.uses_proc = up;
        cg.uses_regex = ur;
        cg.uses_db = ud;
        cg.structs_c = cg.struct_tables();
        cg
    }

    pub fn set_proc_allow(&mut self, allow: Option<Vec<String>>) {
        self.proc_allow = allow;
    }

    pub fn fn_get(&self, qname: &str) -> Option<&'a RirFn> {
        self.fn_index.get(qname).map(|&i| &self.fns[i].1)
    }

    pub fn has_fn(&self, qname: &str) -> bool {
        self.fn_index.contains_key(qname)
    }
}

pub fn generate_c(
    prog: &Prog,
    fns: &[(String, RirFn)],
    entry_qname: &str,
    threaded: bool,
    release: bool,
    proven: &HashSet<String>,
    total_fns: &HashSet<String>,
) -> CResult<String> {
    generate_c_ex(prog, fns, entry_qname, threaded, release, proven, total_fns, None)
}

/// `generate_c` with a baked `!Proc` grant for the native binary
/// (None = deny all proc.run with E903, Some([]) = allow any,
/// Some(list) = binary allowlist matched on name/basename).
#[allow(clippy::too_many_arguments)]
pub fn generate_c_ex(
    prog: &Prog,
    fns: &[(String, RirFn)],
    entry_qname: &str,
    threaded: bool,
    release: bool,
    proven: &HashSet<String>,
    total_fns: &HashSet<String>,
    proc_allow: Option<Vec<String>>,
) -> CResult<String> {
    let mut cg = CGen::new(prog, fns, threaded, release, proven, total_fns);
    cg.set_proc_allow(proc_allow);
    cg.generate(entry_qname)
}

/// Scan RIR for v0.5 battery usage: (proc, regex, db).
fn scan_v05_features(fns: &[(String, RirFn)]) -> (bool, bool, bool) {
    let (mut up, mut ur, mut ud) = (false, false, false);
    for (_q, fn_) in fns {
        for (_bid, blk) in &fn_.blocks {
            for inst in &blk.insts {
                match ig(inst, "op") {
                    Some(Json::Str(op)) if op == "call" => {
                        if let Some(Json::Str(c)) = ig(inst, "callee") {
                            if c.starts_with("std::proc.") {
                                up = true;
                            } else if c.starts_with("std::regex.") {
                                ur = true;
                            } else if c.starts_with("std::db.") {
                                ud = true;
                            }
                        }
                    }
                    Some(Json::Str(op)) if op == "mockbegin" => {
                        if let Some(Json::Str(cap)) = ig(inst, "cap") {
                            if cap == "Proc" {
                                up = true;
                            } else if cap == "DB" {
                                ud = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (up, ur, ud)
}

// --------------------------------------------------------------- compile_c

/// `shutil.which` equivalent (PATH search; on Windows also tries
/// the PATHEXT suffixes `.exe`/`.bat`/`.cmd`/`.com`).
pub fn which(cmd: &str) -> Option<String> {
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

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(m) => m.is_file() && (m.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(p: &std::path::Path) -> bool {
    // Windows: executability is by extension (see exe_candidates).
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

/// `cgen.find_zig`: `zig` on PATH, else `python -m ziglang` when the
/// ziglang module imports.
pub fn find_zig() -> Option<Vec<String>> {
    if let Some(z) = which("zig") {
        return Some(vec![z]);
    }
    let py = which("python3").unwrap_or_else(|| "python3".to_string());
    let ok = std::process::Command::new(&py)
        .args(["-c", "import ziglang"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        // Python records sys.executable; the Rust port has no
        // interpreter identity, so use the same resolved python3.
        return Some(vec![py, "-m".to_string(), "ziglang".to_string()]);
    }
    None
}

/// Content-addressed native object cache (v0.4 #1): native builds
/// compile the generated C to `~/.rift/cache/native/<key>.o`
/// (key = blake2b of CGEN_EPOCH | opt level | threaded | link args
/// | C source), so repeat builds across projects run cc only on a
/// cache miss and link the cached object thereafter. (The Python
/// engine's key has no epoch — see `CGEN_EPOCH`.) The `.c` sidecar
/// sits next to the object for debugging. `$RIFT_CACHE_DIR`
/// overrides the base; `RIFT_NO_NATIVE_CACHE=1` disables.
pub fn native_cache_dir() -> Option<std::path::PathBuf> {
    if let Ok(d) = std::env::var("RIFT_CACHE_DIR") {
        if !d.is_empty() {
            return Some(std::path::PathBuf::from(d).join("native"));
        }
    }
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".rift").join("cache").join("native"))
}

/// Codegen epoch for the native object cache. Bump whenever
/// compile/link assumptions change (cc flags, runtime-helper ABI,
/// driver behavior) — even if the generated C happens to be
/// unchanged — so an upgraded binary can never reuse a stale `.o`.
/// The frozen Python engine keeps the pre-epoch key format, so
/// after an epoch bump the engines no longer share `.o` filenames
/// (one recompile per C body per engine; results identical).
pub const CGEN_EPOCH: &str = "cg5";

fn native_cache_key(
    csrc: &str,
    target: &str,
    link_args: &[String],
    threaded: bool,
    release: bool,
) -> String {
    let _ = target; // native-only cache
    rift_core::hash::content_hash(&format!(
        "native-v1|{}|{}|{}|{}|{}",
        CGEN_EPOCH,
        if release { "-O3" } else { "-O2" },
        if threaded { "1" } else { "0" },
        link_args.join(","),
        csrc
    ))
}

/// Run one cc/zig subprocess; on failure raise the Python-parity
/// `E300: C compilation failed:\n<stderr tail>` error.
fn run_compile_cmd(cmd: &[String]) -> CResult<()> {
    let mut command = std::process::Command::new(&cmd[0]);
    command.args(&cmd[1..]).stdin(std::process::Stdio::null());
    // CPython coerces the C locale to C.UTF-8 in its own
    // environment (PEP 538); the Python oracle's gcc children
    // inherit that, which changes diagnostic quoting. Mirror it.
    let lc_all = std::env::var("LC_ALL").unwrap_or_default();
    let lc_ctype = std::env::var("LC_CTYPE").unwrap_or_default();
    if lc_all.is_empty() && (lc_ctype.is_empty() || lc_ctype == "C" || lc_ctype == "POSIX") {
        command.env("LC_CTYPE", "C.UTF-8");
    }
    let out = command
        .output()
        .map_err(|e| CodegenError(format!("E300: C compilation failed:\n{}", e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: String = stderr
            .chars()
            .skip(stderr.chars().count().saturating_sub(4000))
            .collect();
        return Err(CodegenError(format!(
            "E300: C compilation failed:\n{}",
            tail
        )));
    }
    Ok(())
}

/// `cgen.compile_c`. Returns `out_path` on success.
/// v0.5 std/db link fallback: when `-lsqlite3` is present in the
/// link args, return the same args with the glibc versioned-soname
/// form (`-l:libsqlite3.so.0`) for hosts lacking the dev symlink.
fn sqlite_fallback_args(link_args: &[String]) -> Option<Vec<String>> {
    if link_args.iter().any(|a| a == "-lsqlite3") {
        Some(
            link_args
                .iter()
                .map(|a| {
                    if a == "-lsqlite3" {
                        "-l:libsqlite3.so.0".to_string()
                    } else {
                        a.clone()
                    }
                })
                .collect(),
        )
    } else {
        None
    }
}

pub fn compile_c(
    csrc: &str,
    out_path: &str,
    target: &str,
    link_args: &[String],
    threaded: bool,
    release: bool,
) -> CResult<String> {
    let src_path = format!("{}.c", out_path);
    std::fs::write(&src_path, csrc)
        .map_err(|e| CodegenError(format!("E300: cannot write {}: {}", src_path, e)))?;
    match target {
        "native" => {
            let cc = which("gcc")
                .or_else(|| which("cc"))
                .or_else(|| which("clang"));
            let cc = match cc {
                Some(c) => c,
                None => {
                    return Err(CodegenError(
                        "E300: native backend needs gcc/cc/clang on PATH".to_string(),
                    ))
                }
            };
            // Content-addressed object cache (native only).
            let cache_enabled =
                std::env::var("RIFT_NO_NATIVE_CACHE").map(|v| v != "1").unwrap_or(true);
            if cache_enabled {
                if let Some(dir) = native_cache_dir() {
                    if std::fs::create_dir_all(&dir).is_ok() {
                        let key =
                            native_cache_key(csrc, target, link_args, threaded, release);
                        let obj_path = dir.join(format!("{}.o", key));
                        let link_cmd =
                            |obj: &std::path::Path, largs: &[String]| -> Vec<String> {
                                let mut c: Vec<String> = vec![
                                    cc.clone(),
                                    obj.to_string_lossy().into_owned(),
                                    "-o".to_string(),
                                    out_path.to_string(),
                                ];
                                if threaded {
                                    c.push("-pthread".to_string());
                                }
                                c.extend(largs.iter().cloned());
                                c.push("-lm".to_string());
                                c
                            };
                        if !obj_path.exists() {
                            let c_path = dir.join(format!("{}.c", key));
                            if std::fs::write(&c_path, csrc).is_ok() {
                                let tmp_obj = dir.join(format!(
                                    "{}.tmp{}",
                                    key,
                                    std::process::id()
                                ));
                                let mut cc_cmd: Vec<String> = vec![
                                    cc.clone(),
                                    if release { "-O3" } else { "-O2" }.to_string(),
                                    "-std=c11".to_string(),
                                    "-Wall".to_string(),
                                    "-Wextra".to_string(),
                                    "-Wno-unused-parameter".to_string(),
                                    "-Wno-unused-variable".to_string(),
                                    "-c".to_string(),
                                    c_path.to_string_lossy().into_owned(),
                                    "-o".to_string(),
                                    tmp_obj.to_string_lossy().into_owned(),
                                ];
                                let _ = &mut cc_cmd;
                                match run_compile_cmd(&cc_cmd) {
                                    Ok(()) => {
                                        let _ = std::fs::rename(&tmp_obj, &obj_path);
                                    }
                                    Err(e) => {
                                        let _ = std::fs::remove_file(&tmp_obj);
                                        return Err(e);
                                    }
                                }
                            }
                        }
                        if obj_path.exists() {
                            match run_compile_cmd(&link_cmd(&obj_path, link_args)) {
                                Ok(()) => return Ok(out_path.to_string()),
                                Err(e) => {
                                    // v0.5 std/db: hosts with only
                                    // the versioned soname (no
                                    // libsqlite3.so dev symlink)
                                    // retry -lsqlite3 as
                                    // -l:libsqlite3.so.0 (glibc ld).
                                    if let Some(alt) = sqlite_fallback_args(link_args) {
                                        run_compile_cmd(&link_cmd(&obj_path, &alt))?;
                                        return Ok(out_path.to_string());
                                    }
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
            }
            // Uncached path: single-step compile (original behavior).
            let mut cmd: Vec<String> = vec![
                cc,
                if release { "-O3" } else { "-O2" }.to_string(),
            ];
            for a in [
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Wno-unused-parameter",
                "-Wno-unused-variable",
            ] {
                cmd.push(a.to_string());
            }
            cmd.push(src_path.clone());
            cmd.push("-o".to_string());
            cmd.push(out_path.to_string());
            if threaded {
                cmd.push("-pthread".to_string());
            }
            cmd.extend(link_args.iter().cloned());
            cmd.push("-lm".to_string());
            match run_compile_cmd(&cmd) {
                Ok(()) => Ok(out_path.to_string()),
                Err(e) => {
                    if let Some(alt) = sqlite_fallback_args(link_args) {
                        let mut cmd2: Vec<String> = cmd
                            .iter()
                            .map(|a| {
                                if a == "-lsqlite3" {
                                    "-l:libsqlite3.so.0".to_string()
                                } else {
                                    a.clone()
                                }
                            })
                            .collect();
                        let _ = &mut cmd2;
                        let _ = alt;
                        run_compile_cmd(&cmd2)?;
                        Ok(out_path.to_string())
                    } else {
                        Err(e)
                    }
                }
            }
        }
        "wasi" => {
            if threaded {
                return Err(CodegenError(
                    "E095: threaded par not supported on wasm32-wasi".to_string(),
                ));
            }
            if !link_args.is_empty() {
                return Err(CodegenError(
                    "E095: --link-obj/--link are native-only (not supported for --wasm)"
                        .to_string(),
                ));
            }
            let zig = match find_zig() {
                Some(z) => z,
                None => {
                    return Err(CodegenError(
                        "E300: WASI backend needs `zig` (pip install ziglang)".to_string(),
                    ))
                }
            };
            let mut cmd: Vec<String> = Vec::new();
            cmd.extend(zig);
            for a in ["cc", "-target", "wasm32-wasi"] {
                cmd.push(a.to_string());
            }
            cmd.push(if release { "-O3" } else { "-O2" }.to_string());
            for a in ["-Wno-unused-parameter", "-Wno-unused-variable"] {
                cmd.push(a.to_string());
            }
            cmd.push(src_path.clone());
            cmd.push("-o".to_string());
            cmd.push(out_path.to_string());
            cmd.push("-lm".to_string());
            run_compile_cmd(&cmd)?;
            Ok(out_path.to_string())
        }
        other => {
            // Python raises ValueError(target) here (not CodegenError).
            Err(CodegenError(other.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_cases() {
        assert_eq!(sanitize("main::fib"), "main__fib");
        assert_eq!(sanitize("a.b-c d"), "a_b_c_d");
        assert_eq!(sy("m::f"), "fn_m__f");
        assert_eq!(c_str("a\"b\nç"), "\"a\\\"b\\nç\"");
    }
}
