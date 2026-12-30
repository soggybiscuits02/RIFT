//! `RiftCtx` and capability handlers — transcription of
//! `src/rift/runtime.py`.
//!
//! Every effect dispatches through this vtable: mocks first
//! (newest wins), then the real handler table (with the Python
//! `Err`/`Crypto`/`Env` aliases), recording in trace mode 1 and
//! replaying raw recorded results in trace mode 2.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::rc::Rc;

use rift_core::json::Json;

use crate::rng::PyRandom;
use crate::trap::{RiftTrap, TResult};
use crate::val::{fmt_value, from_json_raw, jsonable, py_float, py_int, py_str, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapKind {
    Fs,
    Net,
    Io,
    Log,
    Clock,
    Rand,
    Unsafe,
    Proc,
    Db,
}

pub struct MockHandler {
    pub effect: String,
    pub map: Vec<(String, Value)>,
}

impl MockHandler {
    pub fn new(effect: &str, mapping: &Value) -> Rc<RefCell<MockHandler>> {
        let mut map: Vec<(String, Value)> = Vec::new();
        if let Value::Dict(rc) = mapping {
            for (k, v) in rc.borrow().iter() {
                let ks = py_str(k);
                if let Some(e) = map.iter_mut().find(|(ek, _)| *ek == ks) {
                    e.1 = v.clone();
                } else {
                    map.push((ks, v.clone()));
                }
            }
        }
        Rc::new(RefCell::new(MockHandler {
            effect: effect.to_string(),
            map,
        }))
    }

    pub(crate) fn lookup(&self, key: &Value) -> TResult<Value> {
        let k = py_str(key);
        match self.map.iter().find(|(ek, _)| *ek == k) {
            Some((_, v)) => Ok(v.clone()),
            None => Err(RiftTrap::fallible(
                "E905",
                format!("mock !{} miss: no entry for '{}'", self.effect, k),
                "",
            )),
        }
    }

    pub fn map_get(&self, key: &str) -> Option<Value> {
        self.map.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }
}

pub struct Ctx {
    pub fuel: Option<i128>,
    pub mem_limit: Option<i128>,
    pub mem_used: i128,
    pub trace_mode: i128,
    pub trace: Vec<Json>,
    pub replay_log: Vec<Json>,
    pub replay_idx: usize,
    pub seed: i128,
    pub deterministic: bool,
    pub clock_fixed: Option<i128>,
    pub fs_root: Option<String>,
    pub net_allowed: bool,
    pub out: Vec<String>,
    pub logs: Vec<String>,
    pub rng: PyRandom,
    pub clock_tick: i128,
    pub mocks: Vec<(String, Rc<RefCell<MockHandler>>)>,
    pub caps: HashMap<String, CapKind>,
    pub blame: bool,
    /// v0.5 `!Proc` grant: `None` = denied (E903), `Some([])` =
    /// allow any binary, `Some(list)` = allowlist of binary names
    /// (matched against the command as given and its basename).
    pub proc_allow: Option<Vec<String>>,
    /// v0.5 `std/db` handles by id (closed on drop).
    pub db_handles: HashMap<i64, crate::db::DbHandle>,
    pub next_db_id: i64,
}

impl Ctx {
    pub fn new() -> Ctx {
        Ctx {
            fuel: None,
            mem_limit: None,
            mem_used: 0,
            trace_mode: 0,
            trace: Vec::new(),
            replay_log: Vec::new(),
            replay_idx: 0,
            seed: 0,
            deterministic: false,
            clock_fixed: None,
            fs_root: None,
            net_allowed: true,
            out: Vec::new(),
            logs: Vec::new(),
            rng: PyRandom::new(0),
            clock_tick: 1_700_000_000,
            mocks: Vec::new(),
            caps: default_caps(),
            blame: false,
            proc_allow: None,
            db_handles: HashMap::new(),
            next_db_id: 0,
        }
    }

    pub fn charge_fuel(&mut self, cost: i128, sym: &str) -> TResult<()> {
        if let Some(f) = self.fuel {
            let nf = f - cost;
            self.fuel = Some(nf);
            if nf < 0 {
                return Err(RiftTrap::with_detail(
                    "E901",
                    "fuel exhausted".to_string(),
                    sym,
                    vec![("fuel".to_string(), Json::Int(0))],
                ));
            }
        }
        Ok(())
    }

    pub fn charge_mem(&mut self, n: i128, sym: &str) -> TResult<()> {
        self.mem_used += n;
        if let Some(limit) = self.mem_limit {
            if self.mem_used > limit {
                return Err(RiftTrap::with_detail(
                    "E902",
                    format!(
                        "memory limit {}B exceeded (used {}B)",
                        limit, self.mem_used
                    ),
                    sym,
                    vec![("mem_limit".to_string(), Json::Int(limit))],
                ));
            }
        }
        Ok(())
    }

    pub fn free_mem(&mut self, n: i128) {
        self.mem_used = (self.mem_used - n).max(0);
    }

    pub fn push_mock(&mut self, effect: &str, handler: Rc<RefCell<MockHandler>>) {
        self.mocks.push((effect.to_string(), handler));
    }

    pub fn pop_mock(&mut self, effect: &str) {
        if let Some(i) = self.mocks.iter().rposition(|(e, _)| e == effect) {
            self.mocks.remove(i);
        }
    }

    pub fn mock_handler(&self, effect: &str) -> Option<Rc<RefCell<MockHandler>>> {
        self.mocks
            .iter()
            .rev()
            .find(|(e, _)| e == effect)
            .map(|(_, h)| h.clone())
    }

    pub fn dispatch(&mut self, effect: &str, op: &str, args: &[Value], sym: &str) -> TResult<Value> {
        if self.trace_mode == 2 {
            // replay: result returned raw (no unjsonable), eff/op only
            if self.replay_idx >= self.replay_log.len() {
                return Err(RiftTrap::with_detail(
                    "E910",
                    "replay log exhausted (trace mismatch)".to_string(),
                    sym,
                    vec![("op".to_string(), Json::Str(op.to_string()))],
                ));
            }
            let entry = self.replay_log[self.replay_idx].clone();
            self.replay_idx += 1;
            let eff = entry.get("eff").and_then(|v| v.as_str()).unwrap_or("");
            let eop = entry.get("op").and_then(|v| v.as_str()).unwrap_or("");
            if eff != effect || eop != op {
                return Err(RiftTrap::new(
                    "E910",
                    format!(
                        "replay mismatch: expected {}.{}, got {}.{} (args {})",
                        eff,
                        eop,
                        effect,
                        op,
                        crate::val::py_tuple_repr(args)
                    ),
                    sym,
                ));
            }
            let result = entry.get("result").cloned().unwrap_or(Json::Null);
            return Ok(from_json_raw(&result));
        }
        let result = self.call_handler(effect, op, args, sym)?;
        if self.trace_mode == 1 {
            self.trace.push(Json::Object(vec![
                ("eff".to_string(), Json::Str(effect.to_string())),
                ("op".to_string(), Json::Str(op.to_string())),
                (
                    "args".to_string(),
                    Json::Array(args.iter().map(jsonable).collect()),
                ),
                ("result".to_string(), jsonable(&result)),
            ]));
        }
        Ok(result)
    }

    fn call_handler(
        &mut self,
        effect: &str,
        op: &str,
        args: &[Value],
        sym: &str,
    ) -> TResult<Value> {
        // print is the observation channel: dict-mocks replace
        // external IO (env/fs/net), never the program's own output
        if op != "print" {
            if let Some(mock) = self.mock_handler(effect) {
                // v0.5 batteries have op-specific mock keys:
                // Proc.run keys on the joined command line, DB ops
                // on the SQL text (open/close need no lookup).
                match (effect, op) {
                    ("Proc", "run") => return proc_mock_op(&mock, args),
                    ("DB", _) => return crate::db::mock_op(self, &mock, op, args),
                    _ => return mock_op(&mock, effect, op, args),
                }
            }
        }
        let kind = match self.caps.get(effect) {
            Some(k) => *k,
            None => {
                return Err(RiftTrap::fallible(
                    "E903",
                    format!("capability !{} denied (no handler)", effect),
                    "",
                ))
            }
        };
        real_op(self, kind, effect, op, args, sym)
    }
}

fn default_caps() -> HashMap<String, CapKind> {
    let mut m = HashMap::new();
    m.insert("FS".to_string(), CapKind::Fs);
    m.insert("Net".to_string(), CapKind::Net);
    m.insert("IO".to_string(), CapKind::Io);
    m.insert("Log".to_string(), CapKind::Log);
    m.insert("Clock".to_string(), CapKind::Clock);
    m.insert("Rand".to_string(), CapKind::Rand);
    m.insert("Unsafe".to_string(), CapKind::Unsafe);
    m.insert("Err".to_string(), CapKind::Unsafe);
    m.insert("Crypto".to_string(), CapKind::Unsafe);
    m.insert("Env".to_string(), CapKind::Io);
    m.insert("Proc".to_string(), CapKind::Proc);
    m.insert("DB".to_string(), CapKind::Db);
    m
}

fn arg0(args: &[Value]) -> Value {
    args.first().cloned().unwrap_or(Value::None)
}

fn mock_read_value(v: &Value) -> Value {
    match v {
        Value::Str(_) => v.clone(),
        _ => Value::Str(fmt_value(v)),
    }
}

fn mock_op(mock: &Rc<RefCell<MockHandler>>, effect: &str, op: &str, args: &[Value]) -> TResult<Value> {
    let h = mock.borrow();
    match op {
        "read" | "get" => {
            let v = h.lookup(&arg0(args))?;
            Ok(mock_read_value(&v))
        }
        "post" => {
            let v = h.lookup(&arg0(args))?;
            Ok(mock_read_value(&v))
        }
        "write" => {
            drop(h);
            let mut h = mock.borrow_mut();
            let path = py_str(&arg0(args));
            let data = args.get(1).cloned().unwrap_or(Value::None);
            if let Some(e) = h.map.iter_mut().find(|(k, _)| *k == path) {
                e.1 = data;
            } else {
                h.map.push((path, data));
            }
            Ok(Value::None)
        }
        "exists" => Ok(Value::Bool(h.map_get(&py_str(&arg0(args))).is_some())),
        _ => {
            // __getattr__ fallback: stored value for arg0
            if !args.is_empty() {
                h.lookup(&args[0])
            } else {
                Err(RiftTrap::fallible(
                    "E905",
                    format!("mock !{} has no op '{}'", effect, op),
                    "",
                ))
            }
        }
    }
}

/// v0.5 `Proc.mock({...})`: key is the joined command line
/// (`"git status"`), value is returned as-is (a ProcOut struct).
fn proc_mock_op(mock: &Rc<RefCell<MockHandler>>, args: &[Value]) -> TResult<Value> {
    let cmd = py_str(&arg0(args));
    let mut parts: Vec<String> = vec![cmd];
    if let Some(Value::List(rc)) = args.get(1) {
        parts.extend(rc.borrow().iter().map(py_str));
    } else if let Some(v) = args.get(1) {
        parts.push(py_str(v));
    }
    let key = parts.join(" ");
    mock.borrow().lookup(&Value::Str(key))
}

fn proc_out_value(code: i64, stdout: String, stderr: String) -> Value {
    Value::dict_from_strs(vec![
        ("__type__".to_string(), Value::Str("ProcOut".to_string())),
        ("code".to_string(), Value::Int(code as i128)),
        ("stdout".to_string(), Value::Str(stdout)),
        ("stderr".to_string(), Value::Str(stderr)),
    ])
}

/// v0.5 `std/proc`: direct exec (never a shell), gated by
/// `Ctx.proc_allow`, fuel charged before spawn and sized by the
/// captured output afterwards; spawn failure is a fallible E904
/// (converted to Err by `!Err` presult, like !FS failures).
fn proc_run(ctx: &mut Ctx, args: &[Value], sym: &str) -> TResult<Value> {
    let cmd = py_str(&arg0(args));
    let mut rest: Vec<String> = Vec::new();
    if let Some(Value::List(rc)) = args.get(1) {
        rest = rc.borrow().iter().map(py_str).collect();
    } else if let Some(v) = args.get(1) {
        rest.push(py_str(v));
    }
    match &ctx.proc_allow {
        None => {
            return Err(RiftTrap::fallible(
                "E903",
                format!(
                    "capability !Proc denied for '{}' (grant with --allow=proc[:binary,...])",
                    cmd
                ),
                sym,
            ));
        }
        Some(list) if !list.is_empty() => {
            let base = cmd.rsplit('/').next().unwrap_or(&cmd);
            if !list.iter().any(|b| b == &cmd || b == base) {
                return Err(RiftTrap::fallible(
                    "E903",
                    format!(
                        "capability !Proc denied for '{}' (not in --allow=proc:{} allowlist)",
                        cmd,
                        list.join(",")
                    ),
                    sym,
                ));
            }
        }
        _ => {}
    }
    ctx.charge_fuel(100, sym)?;
    let spawned = std::process::Command::new(&cmd)
        .args(&rest)
        .stdin(std::process::Stdio::null())
        .output();
    match spawned {
        Err(e) => Err(RiftTrap::fallible(
            "E904",
            format!("!Proc spawn failed: {}: {}", cmd, e),
            sym,
        )),
        Ok(out) => {
            let stdout =
                String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr =
                String::from_utf8_lossy(&out.stderr).into_owned();
            let nbytes = (stdout.len() + stderr.len()) as i128;
            ctx.charge_mem(nbytes, sym)?;
            ctx.charge_fuel(nbytes, sym)?;
            let code = out.status.code().unwrap_or(-1) as i64;
            Ok(proc_out_value(code, stdout, stderr))
        }
    }
}

fn e903_no_op(effect: &str, op: &str, sym: &str) -> RiftTrap {
    RiftTrap::fallible(
        "E903",
        format!("capability !{} has no operation '{}'", effect, op),
        sym,
    )
}

fn real_op(
    ctx: &mut Ctx,
    kind: CapKind,
    effect: &str,
    op: &str,
    args: &[Value],
    sym: &str,
) -> TResult<Value> {
    match (kind, op) {
        (CapKind::Fs, "read") => fs_read(ctx, &arg0(args)),
        (CapKind::Fs, "write") => fs_write(ctx, &arg0(args), &args.get(1).cloned().unwrap_or(Value::None)),
        (CapKind::Fs, "exists") => Ok(Value::Bool(fs_path(ctx, &arg0(args))?.exists())),
        (CapKind::Net, "get") => net_get(ctx, &arg0(args), None),
        (CapKind::Net, "post") => net_get(ctx, &arg0(args), Some(args.get(1).cloned().unwrap_or(Value::None))),
        (CapKind::Io, "print") => {
            ctx.out.push(fmt_value(&arg0(args)));
            Ok(Value::None)
        }
        (CapKind::Io, "env") => {
            let name = py_str(&arg0(args));
            let v = std::env::var_os(&name)
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(Value::Str(v))
        }
        (CapKind::Log, "info") => {
            ctx.logs.push(fmt_value(&arg0(args)));
            Ok(Value::None)
        }
        (CapKind::Clock, "now") => {
            if let Some(fixed) = ctx.clock_fixed {
                Ok(Value::Int(fixed))
            } else if ctx.deterministic {
                ctx.clock_tick += 1;
                Ok(Value::Int(ctx.clock_tick))
            } else {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i128)
                    .unwrap_or(0);
                Ok(Value::Int(secs))
            }
        }
        (CapKind::Rand, "int") => {
            let lo = py_int(&arg0(args)).map_err(|e| RiftTrap::new("E152", e, ""))?;
            let hi = py_int(&args.get(1).cloned().unwrap_or(Value::None))
                .map_err(|e| RiftTrap::new("E152", e, ""))?;
            if hi < lo {
                return Err(RiftTrap::new(
                    "E152",
                    format!("rand.int: empty range {}..{}", lo, hi),
                    "",
                ));
            }
            Ok(Value::Int(ctx.rng.randint(lo, hi)))
        }
        (CapKind::Rand, "float") => Ok(Value::Float(ctx.rng.random())),
        (CapKind::Unsafe, "abort") => Err(RiftTrap::new(
            "E161",
            format!("abort: {}", fmt_value(&arg0(args))),
            "",
        )),
        (CapKind::Proc, "run") => proc_run(ctx, args, sym),
        (CapKind::Db, op) => crate::db::handle(ctx, op, args, sym),
        _ => Err(e903_no_op(effect, op, sym)),
    }
}

// ------------------------------------------------------------- RealFS
/// POSIX `os.path.normpath` (with the `//` double-slash rule).
pub fn normpath(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let bytes = p.as_bytes();
    let mut init_slashes = 0usize;
    if bytes[0] == b'/' {
        init_slashes = 1;
        if bytes.len() > 1 && bytes[1] == b'/' && !(bytes.len() > 2 && bytes[2] == b'/') {
            init_slashes = 2;
        }
    }
    let absolute = init_slashes > 0;
    let prefix = if init_slashes == 2 { "//" } else if absolute { "/" } else { "" };
    let mut stack: Vec<&str> = Vec::new();
    for comp in p.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(last) = stack.last() {
                    if *last != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !absolute {
                    stack.push("..");
                }
            }
            c => stack.push(c),
        }
    }
    let joined = stack.join("/");
    if joined.is_empty() {
        if absolute {
            prefix.to_string()
        } else {
            ".".to_string()
        }
    } else {
        format!("{}{}", prefix, joined)
    }
}

pub(crate) fn fs_path(ctx: &Ctx, p: &Value) -> TResult<std::path::PathBuf> {
    let ps = py_str(p);
    let root = match &ctx.fs_root {
        Some(r) => r.clone(),
        None => std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string()),
    };
    let full = if ps.starts_with('/') {
        normpath(&ps)
    } else {
        normpath(&format!("{}/{}", root, ps))
    };
    if let Some(rroot) = &ctx.fs_root {
        let rroot = normpath(rroot);
        if !(full == rroot || full.starts_with(&format!("{}/", rroot))) {
            return Err(RiftTrap::fallible(
                "E903",
                format!("capability !FS denied: '{}' escapes sandbox root", ps),
                "",
            ));
        }
    }
    Ok(std::path::PathBuf::from(full))
}

fn os_error_str(e: &std::io::Error, path: &str) -> String {
    // Approximate CPython OSError str: "[Errno N] strerror: 'path'"
    match e.raw_os_error() {
        Some(n) => format!("[Errno {}] {}: '{}'", n, strerror(n), path),
        None => format!("{}", e),
    }
}

fn strerror(errno: i32) -> String {
    match errno {
        1 => "Operation not permitted".to_string(),
        2 => "No such file or directory".to_string(),
        13 => "Permission denied".to_string(),
        20 => "Not a directory".to_string(),
        21 => "Is a directory".to_string(),
        22 => "Invalid argument".to_string(),
        28 => "No space left on device".to_string(),
        36 => "File name too long".to_string(),
        17 => "File exists".to_string(),
        _ => format!("Unknown error {}", errno),
    }
}

fn fs_read(ctx: &Ctx, p: &Value) -> TResult<Value> {
    let full = fs_path(ctx, p)?;
    match std::fs::read(&full) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => Ok(Value::Str(s)),
            Err(e) => Err(RiftTrap::fallible(
                "E904",
                {
                    let inner = e;
                    let _ = inner;
                    format!("!FS read failed: {}", os_error_str(&std::io::Error::new(std::io::ErrorKind::InvalidData, "stream did not contain valid UTF-8"), &full.to_string_lossy()))
                },
                "",
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(RiftTrap::fallible(
            "E904",
            format!("!FS read: file not found: {}", py_str(p)),
            "",
        )),
        Err(e) => Err(RiftTrap::fallible(
            "E904",
            format!("!FS read failed: {}", os_error_str(&e, &full.to_string_lossy())),
            "",
        )),
    }
}

fn fs_write(ctx: &Ctx, p: &Value, data: &Value) -> TResult<Value> {
    let full = fs_path(ctx, p)?;
    let text = match data {
        Value::Str(s) => s.clone(),
        _ => fmt_value(data),
    };
    let write = |full: &std::path::Path, text: &str| -> Result<(), std::io::Error> {
        if let Some(dir) = full.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        std::fs::write(full, text)
    };
    match write(&full, &text) {
        Ok(()) => Ok(Value::None),
        Err(e) => Err(RiftTrap::fallible(
            "E904",
            format!("!FS write failed: {}", os_error_str(&e, &full.to_string_lossy())),
            "",
        )),
    }
}

// ------------------------------------------------------------- RealNet
fn net_get(ctx: &Ctx, url: &Value, body: Option<Value>) -> TResult<Value> {
    let url_s = py_str(url);
    if !ctx.net_allowed {
        return Err(RiftTrap::fallible(
            "E903",
            format!("capability !Net denied for '{}' (sandbox)", url_s),
            "",
        ));
    }
    let is_post = body.is_some();
    let fail = |e: String| {
        RiftTrap::fallible(
            "E904",
            if is_post {
                format!("!Net get failed: {}", e)
            } else {
                format!("!Net get failed: {}", e)
            },
            "",
        )
    };
    // std-only HTTP/1.0 client (urllib behaviours beyond plain http
    // are unreachable in the sandbox; errors surface as E904 either
    // way, text differs from urllib's in networked environments).
    let mut current = url_s.clone();
    for _ in 0..10 {
        let (hostport, path) = match parse_http_url(&current) {
            Some(v) => v,
            None => {
                return Err(fail(format!("<urlopen error unknown url type: {}>", current)))
            }
        };
        let mut stream = match std::net::TcpStream::connect(&hostport) {
            Ok(s) => s,
            Err(e) => return Err(fail(format!("<urlopen error {}>", e))),
        };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
        let body_bytes: Vec<u8> = match &body {
            None => Vec::new(),
            Some(Value::Bytes(b)) => b.clone(),
            Some(v) => py_str(v).into_bytes(),
        };
        let mut req = if is_post {
            format!(
                "POST {} HTTP/1.0\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                path,
                hostport,
                body_bytes.len()
            )
            .into_bytes()
        } else {
            format!(
                "GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
                path, hostport
            )
            .into_bytes()
        };
        req.extend_from_slice(&body_bytes);
        if let Err(e) = stream.write_all(&req) {
            return Err(fail(format!("<urlopen error {}>", e)));
        }
        let mut raw = Vec::new();
        if let Err(e) = stream.read_to_end(&mut raw) {
            return Err(fail(format!("<urlopen error {}>", e)));
        }
        let text = crate::val::decode_replace(&raw);
        let (status, headers, resp_body) = split_http(&text);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = header_get(&headers, "location") {
                current = resolve_url(&current, &loc);
                continue;
            }
        }
        if status >= 400 {
            return Err(fail(format!(
                "HTTP Error {}: {}",
                status,
                status_text(status)
            )));
        }
        return Ok(Value::Str(resp_body));
    }
    Err(fail("<urlopen error too many redirects>".to_string()))
}

fn parse_http_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if hostport.is_empty() {
        return None;
    }
    let hp = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{}:80", hostport)
    };
    Some((hp, if path.is_empty() { "/".to_string() } else { path }))
}

fn split_http(text: &str) -> (i64, String, String) {
    let mut parts = text.splitn(2, "\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let mut body = parts.next().unwrap_or("").to_string();
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status: i64 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = lines.collect::<Vec<_>>().join("\n").to_lowercase();
    if headers.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    (status, headers, body)
}

fn dechunk(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        let nl = match rest.find("\r\n") {
            Some(i) => i,
            None => break,
        };
        let size_str = rest[..nl].trim();
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = nl + 2;
        if start + size > rest.len() {
            out.push_str(&rest[start..]);
            break;
        }
        out.push_str(&rest[start..start + size]);
        rest = &rest[start + size..];
        if let Some(stripped) = rest.strip_prefix("\r\n") {
            rest = stripped;
        }
    }
    out
}

fn header_get(headers_lower: &str, name: &str) -> Option<String> {
    for line in headers_lower.lines() {
        if let Some(rest) = line.strip_prefix(&format!("{}:", name)) {
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn resolve_url(base: &str, loc: &str) -> String {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    if let Some(stripped) = base.strip_prefix("http://") {
        return if let Some(path) = loc.strip_prefix('/') {
            let host = stripped.split('/').next().unwrap_or("");
            format!("http://{}/{}", host, path)
        } else {
            match base.rfind('/') {
                Some(i) => format!("{}/{}", &base[..i], loc),
                None => loc.to_string(),
            }
        };
    }
    loc.to_string()
}

fn status_text(status: i64) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// Helper re-exported for the machine's `int()` coercions in Rand.
pub fn to_py_float(v: &Value) -> TResult<f64> {
    py_float(v).map_err(|e| RiftTrap::new("E153", e, ""))
}

pub fn to_py_int(v: &Value) -> TResult<i128> {
    py_int(v).map_err(|e| RiftTrap::new("E153", e, ""))
}
