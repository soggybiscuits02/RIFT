//! `rift` — the single static RIFT CLI binary (v0.4 #1).
//!
//! Mirrors `src/rift/cli.py`'s subcommand surface on the native
//! engines (rift-core loaders/checker, rift-interp execution +
//! Tier-2 prover + equiv + test runner, rift-cgen native/WASI
//! builds, riftd dev-mcp servers) with byte-identical agent/human
//! rendering for the commands it implements:
//!
//!   init check run sandbox record replay test equiv build fmt
//!   map impact slice patch mutate eval spec daemon dev-mcp
//!   mcp tools bindgen migrate import-py import-ts
//!
//! `rift check` (plain) auto-daemonizes: on first use it spawns a
//! detached `rift daemon` (idle-exit after 15m, `RIFT_DAEMON_IDLE_SECS`
//! to tune, 0 disables) bound to a per-target AF_UNIX socket and
//! answers `rift_check` over it; later invocations are a socket
//! round-trip. `RIFT_NO_DAEMON=1` / `check --no-daemon` forces the
//! in-process path. The remaining Python-CLI surfaces (`mcp`
//! public @tool server, `tools`, `bindgen`, `migrate`,
//! `import-py`/`import-ts`, `--zipapp`/`--lib` packaging) are
//! reimplemented natively (Option C, zero-Python parity) over the
//! same engines.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
/// The AF_UNIX auto-daemon is unix-only; on Windows try_connect /
/// ensure_daemon return None and checks run in-process (dev-mcp
/// over stdio is unaffected). This alias keeps signatures compiling.
#[cfg(not(unix))]
type UnixStream = std::net::TcpStream;
use std::time::Instant;

use rift_core::ast::{FileAst, Item};
use rift_core::dialect;
use rift_core::fmt::{format_item, format_source};
use rift_core::hash::content_hash;
use rift_core::json::{dumps_str, py_str_repr, Json};
use rift_core::loader::{
    apply_safe_fixes, discover_files, emit_diags, group_diags_by_file, load_program,
    spec_lock_diags, store_for, target_dir, LoadError, LoadedProgram,
};
use rift_core::parser::SourceError;
use rift_core::store::{cache_dir_for, PatchError};
use rift_core::types::{prepare_program, Checker, Prog};

use rift_interp::machine::Machine;
use rift_interp::runtime::Ctx;
use rift_interp::{find_main, fn_cache_keys, lower_cached, make_ctx};

mod bindgen;
mod mcp;
mod migrate;
mod zipapp;

const VERSION: &str = "0.5.1";
const SPEC_COMPACT: &str = include_str!("spec_compact.txt");

// ------------------------------------------------------------------ small helpers

fn js(s: &str) -> Json {
    Json::Str(s.to_string())
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// Python `json.dumps(..., separators=(",", ":"))` (ensure_ascii=True).
fn agent_line(pairs: Vec<(&str, Json)>) -> String {
    obj(pairs).dumps(true)
}

/// Python `json.dumps(obj)` default separators (`", "`, `": "`).
fn agent_line_default_seps(pairs: &[(&str, Json)]) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}: {}", dumps_str(k, true), v.dumps(true)))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

fn e095(agent: bool, msg: &str) -> i32 {
    if agent {
        println!("{}", agent_line(vec![("id", js("E095")), ("msg", js(msg))]));
    } else {
        eprintln!("error: E095: {}", msg);
    }
    1
}

fn e300(agent: bool, msg: &str) -> i32 {
    if agent {
        println!("{}", agent_line(vec![("id", js("E300")), ("msg", js(msg))]));
    } else {
        eprintln!("error: {}", msg);
    }
    1
}

#[derive(Clone)]
struct G {
    agent: bool,
    lock_spec: bool,
    python_sock: Option<String>,
}

fn cwd() -> String {
    std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string())
}

fn parse_int_reward(s: Option<&str>) -> Option<i128> {
    let s = s?;
    let s = s.replace('_', "");
    let s = s.trim();
    let upper = s.to_ascii_uppercase();
    let (num, mult) = if upper.ends_with("MB") {
        (&s[..s.len() - 2], 1024 * 1024i128)
    } else if upper.ends_with("KB") {
        (&s[..s.len() - 2], 1024 * 1024i128 / 1024)
    } else {
        (s, 1i128)
    };
    num.trim().parse::<i128>().ok().map(|v| v * mult)
}

// --------------------------------------------------------------- arg parsing

/// Minimal surface parser: `--flag value`, `--flag=value`, boolean
/// `--flag`, positionals (a lone `-` is a positional).
#[derive(Default)]
struct P {
    pos: Vec<String>,
    bools: HashSet<String>,
    vals: HashMap<String, Vec<String>>,
}

impl P {
    fn parse(rest: &[String], value_flags: &[&str]) -> P {
        let mut p = P::default();
        let mut i = 0;
        while i < rest.len() {
            let a = &rest[i];
            if let Some(eq) = a.strip_prefix("--") {
                if let Some((name, val)) = eq.split_once('=') {
                    p.vals.entry(name.to_string()).or_default().push(val.to_string());
                } else if value_flags.contains(&eq) {
                    if i + 1 < rest.len() {
                        i += 1;
                        p.vals.entry(eq.to_string()).or_default().push(rest[i].clone());
                    } else {
                        p.vals.entry(eq.to_string()).or_default();
                    }
                } else {
                    p.bools.insert(eq.to_string());
                }
            } else if a == "-o" {
                if i + 1 < rest.len() {
                    i += 1;
                    p.vals.entry("out".to_string()).or_default().push(rest[i].clone());
                }
            } else if let Some(v) = a.strip_prefix("-o") {
                if !v.is_empty() {
                    p.vals.entry("out".to_string()).or_default().push(v.to_string());
                } else {
                    p.pos.push(a.clone());
                }
            } else {
                p.pos.push(a.clone());
            }
            i += 1;
        }
        p
    }

    fn flag(&self, name: &str) -> bool {
        self.bools.contains(name)
    }

    fn val(&self, name: &str) -> Option<String> {
        self.vals.get(name).and_then(|v| v.first()).cloned()
    }

    fn vals(&self, name: &str) -> Vec<String> {
        self.vals.get(name).cloned().unwrap_or_default()
    }

    fn pos1(&self, idx: usize) -> Option<String> {
        self.pos.get(idx).cloned()
    }
}

// ------------------------------------------------------------------ loading

/// `cli._load_or_report` + lock-spec extension (mirrors the Rust
/// example drivers). Returns None after printing diagnostics.
fn load_or_report(target: &str, g: &G) -> Option<LoadedProgram> {
    match load_program(target) {
        Ok(mut l) => {
            if g.lock_spec {
                let extra = spec_lock_diags(&l.checker.prog, &target_dir(target));
                l.diags.extend(extra);
            }
            Some(l)
        }
        Err(LoadError::Failure(f)) => {
            for (file, code, line, col, msg) in &f.rows {
                if g.agent {
                    println!(
                        "{}",
                        agent_line(vec![
                            ("id", js(code)),
                            ("loc", js(&format!("{}:{}:{}", file, line, col))),
                            ("msg", js(msg)),
                        ])
                    );
                } else {
                    eprintln!("{}:{}:{}: {} {}", file, line, col, code, msg);
                }
            }
            None
        }
        Err(LoadError::Other(m)) => {
            eprintln!("error: {}", m);
            None
        }
    }
}

fn emit_loaded_diags(loaded: &LoadedProgram, agent: bool) {
    for line in emit_diags(&loaded.diags, &loaded.filemap, agent) {
        if agent {
            println!("{}", line);
        } else {
            eprintln!("{}", line);
        }
    }
}

/// Tier-0 gate: true when the loaded program is clean.
fn gate(loaded: &LoadedProgram, g: &G) -> bool {
    if loaded.diags.is_empty() {
        true
    } else {
        emit_loaded_diags(loaded, g.agent);
        false
    }
}

/// `cli.cmd_check` cache accounting (item markers under
/// `<root>/.rift/cache`, shared with the Python oracle).
fn cache_stats(loaded: &LoadedProgram) -> (i128, i128) {
    let mut hits: i128 = 0;
    let mut total: i128 = 0;
    let mut mods: Vec<&(String, FileAst)> = loaded.checker.prog.modules.iter().collect();
    mods.sort_by(|a, b| a.0.cmp(&b.0));
    for (mod_name, file) in mods {
        for item in &file.items {
            if let Item::Fn(decl) = item {
                let k = format!(
                    "{}::{}={}",
                    mod_name,
                    decl.name,
                    content_hash(&format_item(item))
                );
                total += 1;
                let kk = content_hash(&format!("{}|{}", rift_interp::CACHE_VERSION, k));
                if std::path::Path::new(&cache_dir_for(&loaded.root))
                    .join(format!("item_{}.json", kk))
                    .exists()
                {
                    hits += 1;
                }
            }
        }
    }
    (hits, total - hits)
}

// ------------------------------------------------------------------ daemon (auto-daemonize, v0.4 #1)

fn daemon_socket_path(abs_target: &str) -> String {
    if let Ok(s) = std::env::var("RIFT_DAEMON_SOCK") {
        if !s.is_empty() {
            return s;
        }
    }
    let h = content_hash(abs_target);
    std::env::temp_dir()
        .join(format!("rift-daemon-{}.sock", &h[..16]))
        .to_string_lossy()
        .into_owned()
}

fn abs_target(target: &str) -> String {
    let dir = target_dir(target);
    match std::fs::canonicalize(&dir) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => {
            if dir.is_absolute() {
                norm_abs(&dir.to_string_lossy())
            } else {
                norm_abs(&format!("{}/{}", cwd(), dir.to_string_lossy()))
            }
        }
    }
}

fn norm_abs(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    format!("/{}", out.join("/"))
}

/// Native-build output path: Windows toolchains (MinGW gcc, cl)
/// append `.exe` when the `-o` name has no extension, so name the
/// output explicitly and execute/chmod the same path.
fn exe_path(p: &str) -> String {
    #[cfg(windows)]
    {
        if p.ends_with(".exe") {
            p.to_string()
        } else {
            format!("{}.exe", p)
        }
    }
    #[cfg(not(windows))]
    {
        p.to_string()
    }
}

fn try_connect(sock: &str) -> Option<UnixStream> {
    #[cfg(unix)]
    {
        UnixStream::connect(sock).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = sock;
        None
    }
}

/// Ensure a daemon answers on `sock`; spawn a detached
/// `rift daemon` (idle-exit default 15m) when nothing listens.
fn ensure_daemon(sock: &str, abs_tgt: &str) -> Option<UnixStream> {
    #[cfg(not(unix))]
    {
        // No AF_UNIX daemon on this platform: callers fall back to
        // the in-process check path (dev-mcp stdio still works).
        let _ = (sock, abs_tgt);
        None
    }
    #[cfg(unix)]
    {
    if let Some(s) = try_connect(sock) {
        return Some(s);
    }
    if std::env::var("RIFT_NO_AUTO_DAEMON").map(|v| v == "1").unwrap_or(false) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .arg(sock)
        .arg(abs_tgt)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().ok()?;
    for _ in 0..80 {
        std::thread::sleep(std::time::Duration::from_millis(25));
        if let Some(s) = try_connect(sock) {
            return Some(s);
        }
    }
    None
    }
}

fn daemon_human_diag(d: &Json) -> String {
    match d {
        Json::Str(s) => match Json::parse(s) {
            Ok(o) => daemon_human_diag(&o),
            Err(_) => s.clone(),
        },
        Json::Object(_) => {
            let get = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mut s = format!("{}: {} {}", get("loc"), get("id"), get("msg"));
            let (have, need) = (get("have"), get("need"));
            if !have.is_empty() || !need.is_empty() {
                s.push_str(&format!("  have={} need={}", have, need));
            }
            s
        }
        _ => String::new(),
    }
}

/// Plain-`check` fast path over the auto-daemon. Returns Some(rc)
/// when the daemon answered (successfully or not).
fn abs_request_target(target: &str) -> String {
    // The daemon request carries the target as given (a file target
    // checks just that file, like the in-process Python path);
    // only the socket/default binding is keyed by directory.
    let p = std::path::Path::new(target);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::path::Path::new(&cwd()).join(p)
    };
    match std::fs::canonicalize(&joined) {
        Ok(c) => c.to_string_lossy().into_owned(),
        Err(_) => norm_abs(&joined.to_string_lossy()),
    }
}

fn daemon_check(target: &str, g: &G, t0: Instant) -> Option<i32> {
    let abs_tgt = abs_target(target);
    let sock = daemon_socket_path(&abs_tgt);
    let mut stream = ensure_daemon(&sock, &abs_tgt)?;
    let req_target = abs_request_target(target);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(60)));
    let req = obj(vec![
        ("id", Json::Int(1)),
        ("tool", js("rift_check")),
        (
            "arguments",
            obj(vec![
                ("target", js(&req_target)),
                ("lock_spec", Json::Bool(g.lock_spec)),
            ]),
        ),
    ]);
    if stream.write_all(format!("{}\n", req.dumps(true)).as_bytes()).is_err() {
        return None;
    }
    let _ = stream.flush();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(n) if n > 0 => {}
        _ => return None,
    }
    let resp = Json::parse(line.trim()).ok()?;
    let result = resp.get("result")?.clone();
    let ok = matches!(result.get("ok"), Some(Json::Bool(true)));
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let diags: Vec<Json> = match result.get("diagnostics") {
        Some(Json::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    if !ok {
        for d in &diags {
            if g.agent {
                match d {
                    Json::Str(s) => println!("{}", s),
                    other => println!("{}", other.dumps(true)),
                }
            } else {
                eprintln!("{}", daemon_human_diag(d));
            }
        }
        return Some(1);
    }
    let files = result.get("files").and_then(|v| v.as_int()).unwrap_or(0);
    let (hits, misses) = match result.get("cache") {
        Some(c) => (
            c.get("hits").and_then(|v| v.as_int()).unwrap_or(0),
            c.get("misses").and_then(|v| v.as_int()).unwrap_or(0),
        ),
        None => (0, 0),
    };
    if g.agent {
        println!(
            "{{\"ok\":true,\"files\":{},\"cache\":{{\"hits\":{},\"misses\":{}}},\"ms\":{:.1}}}",
            files, hits, misses, ms
        );
    } else {
        println!(
            "ok — {} file(s), cache {} hit/{} miss, {:.1}ms",
            files, hits, misses, ms
        );
    }
    Some(0)
}

// ------------------------------------------------------------------ check

fn cmd_check(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &[]); // all check flags are boolean
    // bool flags handled by name:
    let prove = p.flag("prove");
    let emit_smt = p.flag("emit-smt");
    let fix = p.flag("fix");
    let dry_run = p.flag("dry-run");
    let no_daemon = p.flag("no-daemon");
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());

    if prove {
        let loaded = match load_or_report(&target, g) {
            Some(l) => l,
            None => return 1,
        };
        if !gate(&loaded, g) {
            return 1;
        }
        return cmd_prove(&loaded, emit_smt, g);
    }
    if fix {
        let loaded = match load_or_report(&target, g) {
            Some(l) => l,
            None => return 1,
        };
        return cmd_check_fix(loaded, &target, dry_run, g);
    }
    let t0 = Instant::now();
    let no_daemon_env = std::env::var("RIFT_NO_DAEMON").map(|v| v == "1").unwrap_or(false);
    if !no_daemon && !no_daemon_env {
        if let Some(rc) = daemon_check(&target, g, t0) {
            return rc;
        }
    }
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    let (hits, misses) = cache_stats(&loaded);
    if !loaded.diags.is_empty() {
        emit_loaded_diags(&loaded, g.agent);
        return 1;
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if g.agent {
        println!(
            "{{\"ok\":true,\"files\":{},\"cache\":{{\"hits\":{},\"misses\":{}}},\"ms\":{:.1}}}",
            loaded.files.len(),
            hits,
            misses,
            ms
        );
    } else {
        println!(
            "ok — {} file(s), cache {} hit/{} miss, {:.1}ms",
            loaded.files.len(),
            hits,
            misses,
            ms
        );
    }
    0
}

/// Python `repr` of a counterexample dict.
fn py_dict_repr(v: &Json) -> String {
    match v {
        Json::Object(pairs) => {
            let items: Vec<String> = pairs
                .iter()
                .map(|(k, val)| {
                    let vs = match val {
                        Json::Bool(b) => if *b { "True" } else { "False" }.to_string(),
                        Json::Int(i) => i.to_string(),
                        Json::Float(f) => {
                            let s = format!("{}", f);
                            s
                        }
                        Json::Str(s) => py_str_repr(s),
                        _ => "?".to_string(),
                    };
                    format!("{}: {}", py_str_repr(k), vs)
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        _ => "{}".to_string(),
    }
}

fn cmd_prove(loaded: &LoadedProgram, emit_smt: bool, g: &G) -> i32 {
    let prog = &loaded.checker.prog;
    let fns = rift_rir::lower_program(prog, &loaded.checker);
    let workdir = cwd();
    let make_machine = |sd: i64| -> rift_interp::Machine<'_> {
        let ctx = rift_interp::make_ctx(
            Some(10_000_000),
            None,
            false,
            sd as i128,
            Some(workdir.clone()),
            false,
            0,
            Vec::new(),
        );
        rift_interp::Machine::new(Some(prog), fns.clone(), ctx, true)
    };
    let results =
        rift_interp::prove::prove_program_fuzz(prog, true, &make_machine);
    if emit_smt {
        for r in &results {
            println!(";; {} status={}", r.symbol, r.status);
            println!("{}", r.smt);
        }
        return 0;
    }
    let mut worst = 0i32;
    for r in &results {
        for iss in &r.issues {
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![
                        ("id", js(iss.split(':').next().unwrap_or(""))),
                        ("sym", js(&r.symbol)),
                        ("msg", js(iss)),
                    ])
                );
            } else {
                eprintln!("{}: {}", r.symbol, iss);
            }
            worst = 1;
        }
        for ob in &r.detail {
            if ob.status == "refuted" {
                let id = if ob.kind == "termination" { "E221" } else { "E230" };
                let ce = ob.counterexample.clone().unwrap_or_else(|| Json::Object(vec![]));
                if g.agent {
                    let mut pairs: Vec<(&str, Json)> = vec![
                        ("id", js(id)),
                        ("sym", js(&r.symbol)),
                        ("loc", js(&format!("{}:{}", r.symbol, ob.line))),
                        ("msg", js(&ob.msg)),
                        ("counterexample", ce.clone()),
                    ];
                    if let Some(ins) = &ob.fix {
                        pairs.push(("fix", obj(vec![("ins", js(ins))])));
                    }
                    println!("{}", agent_line(pairs));
                } else {
                    eprintln!(
                        "{}:{}: {} {} counterexample={}",
                        r.symbol,
                        ob.line,
                        id,
                        ob.msg,
                        py_dict_repr(&ce)
                    );
                }
                worst = 1;
            } else if ob.status == "unknown" {
                let msg = format!("smt unknown/timeout: {}", ob.msg);
                if g.agent {
                    println!(
                        "{}",
                        agent_line(vec![
                            ("id", js("E232")),
                            ("sym", js(&r.symbol)),
                            ("loc", js(&format!("{}:{}", r.symbol, ob.line))),
                            ("msg", js(&msg)),
                        ])
                    );
                } else {
                    eprintln!("{}:{}: E232 {}", r.symbol, ob.line, msg);
                }
                worst = 1;
            }
        }
        if g.agent {
            let mut pairs: Vec<(&str, Json)> = vec![
                ("symbol", js(&r.symbol)),
                ("status", js(&r.status)),
                ("obligations", Json::Int(r.obligations as i128)),
                ("unsupported", Json::Int(r.unsupported as i128)),
            ];
            if let Some(fz) = &r.fuzz {
                pairs.push(("fuzz", fz.clone()));
            }
            println!("{}", agent_line(pairs));
        } else {
            println!(
                "{}: {} ({} obligations, {} unsupported)",
                r.symbol, r.status, r.obligations, r.unsupported
            );
        }
        if ["refuted", "unknown", "unsupported", "failed"].contains(&r.status.as_str()) {
            worst = worst.max(1);
        } else if r.status == "solver-missing" {
            worst = worst.max(3);
        }
    }
    worst
}

fn cmd_check_fix(mut loaded: LoadedProgram, target: &str, dry: bool, g: &G) -> i32 {
    let mut applied_total: i128 = 0;
    let mut changed_files: Vec<String> = Vec::new();
    for _round in 0..3 {
        let by_file = group_diags_by_file(&loaded.diags, &loaded.filemap);
        let mut round_applied: i128 = 0;
        let mut pending: Vec<(String, String, String)> = Vec::new();
        let empty: Vec<rift_core::diag::Diagnostic> = Vec::new();
        for entry in &loaded.files {
            let abspath = match &entry.abspath {
                Some(a) => a.clone(),
                None => continue,
            };
            let src_fix =
                dialect::normalize_for_fix(&entry.source, &entry.module, &entry.display);
            let fdiags: &[rift_core::diag::Diagnostic] = if src_fix != entry.source {
                &empty
            } else {
                by_file
                    .iter()
                    .find(|(k, _)| *k == entry.display)
                    .map(|(_, v)| v.as_slice())
                    .unwrap_or(&[])
            };
            let (mut new_src, n) = apply_safe_fixes(&src_fix, fdiags);
            if n == 0 {
                if let Ok(cand) = format_source(&src_fix, &entry.module) {
                    if cand != src_fix {
                        new_src = cand;
                    }
                }
            }
            if new_src != entry.source {
                round_applied += if n > 0 { n as i128 } else { 1 };
                pending.push((abspath, entry.display.clone(), new_src));
            }
        }
        applied_total += round_applied;
        if pending.is_empty() {
            break;
        }
        changed_files = pending.iter().map(|(_, d, _)| d.clone()).collect();
        if dry {
            break;
        }
        for (abspath, _display, new_src) in &pending {
            if let Err(e) = std::fs::write(abspath, new_src) {
                eprintln!("error: {}", e);
                return 1;
            }
        }
        match load_or_report(target, g) {
            Some(l) => loaded = l,
            None => return 1,
        }
        if loaded.diags.is_empty() {
            break;
        }
    }
    let remaining = loaded.diags.len() as i128;
    if g.agent {
        println!(
            "{}",
            agent_line(vec![
                ("ok", Json::Bool(loaded.diags.is_empty())),
                (
                    "fix",
                    obj(vec![
                        ("applied", Json::Int(applied_total)),
                        (
                            "files",
                            Json::Array(changed_files.iter().map(|f| js(f)).collect()),
                        ),
                        ("dry_run", Json::Bool(dry)),
                        ("remaining", Json::Int(remaining)),
                    ]),
                ),
            ])
        );
    } else if applied_total > 0 && !dry {
        println!(
            "applied {} fix(es) in {}",
            applied_total,
            if changed_files.is_empty() {
                "-".to_string()
            } else {
                changed_files.join(", ")
            }
        );
    } else if dry && !changed_files.is_empty() {
        println!(
            "would apply fixes in {} (dry-run)",
            changed_files.join(", ")
        );
    }
    if !loaded.diags.is_empty() {
        emit_loaded_diags(&loaded, g.agent);
        return 1;
    }
    0
}

// ------------------------------------------------------------------ run family

#[derive(Default)]
struct RunOpts {
    target: Option<String>,
    native: bool,
    threaded: bool,
    link_obj: Vec<String>,
    link: Vec<String>,
    fuel: Option<String>,
    mem: Option<String>,
    seed: i128,
    allow: Vec<String>,
    out: Option<String>,
    trace: Option<String>,
    filter: Option<String>,
    iterations: Option<String>,
    blame: bool,
}

fn parse_run_opts(rest: &[String]) -> (RunOpts, Vec<String>) {
    let p = P::parse(
        rest,
        &[
            "fuel", "mem", "seed", "allow", "link-obj", "link", "out", "trace", "filter",
            "iterations",
        ],
    );
    let mut o = RunOpts {
        native: p.flag("native"),
        threaded: p.flag("threaded"),
        blame: p.flag("blame"),
        link_obj: p.vals("link-obj"),
        link: p.vals("link"),
        fuel: p.val("fuel"),
        mem: p.val("mem"),
        seed: p
            .val("seed")
            .and_then(|s| s.parse::<i128>().ok())
            .unwrap_or(0),
        allow: p.vals("allow"),
        out: p.val("out"),
        trace: p.val("trace"),
        filter: p.val("filter"),
        iterations: p.val("iterations"),
        ..Default::default()
    };
    o.target = p.pos1(0);
    let extra: Vec<String> = p.pos.iter().skip(1).cloned().collect();
    (o, extra)
}

fn link_args_of(o: &RunOpts) -> Vec<String> {
    let mut out: Vec<String> = o.link_obj.clone();
    for lib in &o.link {
        if lib.starts_with('-')
            || lib.starts_with('/')
            || lib.ends_with(".so")
            || lib.ends_with(".a")
            || lib.ends_with(".o")
            || lib.contains('/')
        {
            out.push(lib.clone());
        } else {
            out.push(format!("-l{}", lib));
        }
    }
    out
}

/// v0.5 `!Proc` grant from `--allow` values: `--allow proc`
/// allows any binary, `--allow proc:git,ls` (repeatable) allows
/// those binaries (matched by name or basename at runtime).
/// None = deny all real `proc.run` with E903.
fn proc_grant_of(allow: &[String]) -> Option<Vec<String>> {
    let mut grant: Option<Vec<String>> = None;
    for a in allow {
        if a == "proc" || a == "proc:" {
            return Some(Vec::new());
        }
        if let Some(rest) = a.strip_prefix("proc:") {
            let g = grant.get_or_insert_with(Vec::new);
            for b in rest.split(',') {
                if !b.is_empty() {
                    g.push(b.to_string());
                }
            }
        }
    }
    grant
}

fn run_args_ctx(o: &RunOpts, sandbox: bool) -> Ctx {
    let fuel = parse_int_reward(o.fuel.as_deref());
    let mem = parse_int_reward(o.mem.as_deref());
    let mut fs_root: Option<String> = None;
    let mut allow_net = !sandbox;
    for a in &o.allow {
        for part in a.split(',') {
            if let Some(rest) = part.strip_prefix("fs:") {
                let abs = if rest.starts_with('/') {
                    rest.to_string()
                } else {
                    format!("{}/{}", cwd(), rest)
                };
                fs_root = Some(rift_interp::runtime::normpath(&abs));
            } else if part.starts_with("net:") {
                allow_net = true;
            }
        }
    }
    if sandbox && fs_root.is_none() {
        fs_root = Some(cwd());
    }
    let mut ctx = make_ctx(fuel, mem, sandbox, o.seed, fs_root, allow_net, 0, Vec::new());
    ctx.blame = o.blame;
    ctx.proc_allow = proc_grant_of(&o.allow);
    ctx
}

/// Shared `cli.run_main` core (interpreted execution + output /
/// trace rendering).
fn run_main_core(
    prog: &Prog,
    checker: &Checker,
    root: &str,
    prefer: Option<&str>,
    first_file: &str,
    ctx: Ctx,
    out: Option<String>,
    agent: bool,
) -> i32 {
    let fns = lower_cached(checker, root);
    let main_sym = match find_main(prog, prefer) {
        Some(s) => s,
        None => {
            if agent {
                println!(
                    "{}",
                    agent_line_default_seps(&[
                        ("id", js("E000")),
                        ("msg", js("no fn main() found in program")),
                        ("need", js("fn main()")),
                    ])
                );
            } else {
                eprintln!("error: no fn main() found in program");
            }
            return 1;
        }
    };
    let mut machine = Machine::new(Some(prog), fns, ctx, true);
    match machine.call_checked(&main_sym, Vec::new()) {
        Ok(_) => {
            for line in &machine.ctx.out {
                println!("{}", line);
            }
            let trace_mode = machine.ctx.trace_mode;
            if trace_mode == 1 {
                let out_path = out.unwrap_or_else(|| "trace.rlog".to_string());
                let mut content = String::new();
                for e in &machine.ctx.trace {
                    content.push_str(&e.dumps(true));
                    content.push('\n');
                }
                let _ = std::fs::write(&out_path, content);
                if agent {
                    println!(
                        "{}",
                        agent_line_default_seps(&[
                            ("recorded", Json::Int(machine.ctx.trace.len() as i128)),
                            ("file", js(&out_path)),
                        ])
                    );
                } else {
                    eprintln!(
                        "recorded {} capability calls -> {}",
                        machine.ctx.trace.len(),
                        out_path
                    );
                }
            }
            if trace_mode == 2 && machine.ctx.replay_idx < machine.ctx.replay_log.len() {
                eprintln!("warning: replay consumed {}/{} entries",
                    machine.ctx.replay_idx,
                    machine.ctx.replay_log.len());
            }
            0
        }
        Err(t) => {
            let out: Vec<String> = machine.ctx.out.drain(..).collect();
            for line in &out {
                println!("{}", line);
            }
            if agent {
                println!("{}", t.to_agent(first_file));
            } else {
                let mut s = format!("ERROR {} {}", t.code, t.msg);
                if !t.sym.is_empty() {
                    s.push_str(&format!(" (at {})", t.sym));
                }
                eprintln!("{}", s);
                for ln in &machine.ctx.logs {
                    eprintln!("  log: {}", ln);
                }
            }
            1
        }
    }
}

fn loaded_run_main(loaded: &LoadedProgram, ctx: Ctx, o: &RunOpts, agent: bool) -> i32 {
    let root = cwd();
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let first_file = loaded.files.first().map(|f| f.display.clone()).unwrap_or_default();
    run_main_core(
        &loaded.checker.prog,
        &loaded.checker,
        &root,
        prefer.as_deref(),
        &first_file,
        ctx,
        o.out.clone(),
        agent,
    )
}

fn run_native(loaded: &LoadedProgram, o: &RunOpts, g: &G) -> i32 {
    let prog = &loaded.checker.prog;
    let fns = lower_cached(&loaded.checker, &loaded.root);
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let entry = match find_main(prog, prefer.as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("error: no fn main() found");
            return 1;
        }
    };
    // Per-symbol entry keys (own text + dep interfaces): any
    // edit that can alter RIR — including a type-definition-only
    // edit — changes the tag and re-links the binary.
    let mut sorted_keys = fn_cache_keys(&loaded.checker);
    sorted_keys.sort();
    let bundle_key = content_hash(&format!(
        "{}|{}",
        rift_interp::CACHE_VERSION,
        sorted_keys.join("|")
    ));
    let bindir = std::path::Path::new(&loaded.root)
        .join(".rift")
        .join("native");
    let _ = std::fs::create_dir_all(&bindir);
    let threaded = o.threaded;
    let mut link_args = link_args_of(o);
    let proc_grant = proc_grant_of(&o.allow);
    let mut cache_tag = bundle_key.clone();
    // Codegen epoch: the bundle key covers sources only, so a
    // binary upgrade whose generated C changed (runtime helpers,
    // flags) must not reuse the previously linked binary.
    cache_tag.push_str(&format!("_{}", rift_cgen::CGEN_EPOCH));
    if threaded {
        cache_tag.push_str("_thr");
    }
    if !link_args.is_empty() {
        cache_tag.push_str(&format!("_lnk{}", &content_hash(&link_args.join("|"))[..8]));
    }
    // The !Proc grant is baked into the C, so it must key the
    // cached binary (different grants -> different binaries).
    if let Some(gr) = &proc_grant {
        if gr.is_empty() {
            cache_tag.push_str("_prcall");
        } else {
            cache_tag.push_str(&format!("_prc{}", &content_hash(&gr.join(","))[..8]));
        }
    }
    let binary = bindir.join(exe_path(&cache_tag));
    if !binary.exists() {
        let empty: HashSet<String> = HashSet::new();
        let csrc = match rift_cgen::generate_c_ex(
            prog,
            &fns,
            &entry,
            threaded,
            false,
            &empty,
            &empty,
            proc_grant.clone(),
        ) {
            Ok(s) => s,
            Err(e) => return e300(g.agent, &e.0),
        };
        // v0.5 std/db: auto-link system sqlite3 when the program
        // uses db.* (compile_c retries the versioned soname).
        if csrc.contains("sqlite3_open_v2")
            && !link_args.iter().any(|a| a.contains("sqlite3"))
        {
            link_args.push("-lsqlite3".to_string());
        }
        let binary_s = binary.to_string_lossy().into_owned();
        if let Err(e) =
            rift_cgen::compile_c(&csrc, &binary_s, "native", &link_args, threaded, false)
        {
            return e300(g.agent, &e.0);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755));
        }
    }
    let mut cmd = std::process::Command::new(&binary);
    if let Some(f) = parse_int_reward(o.fuel.as_deref()) {
        cmd.env("RIFT_FUEL", f.to_string());
    }
    if let Some(m) = parse_int_reward(o.mem.as_deref()) {
        cmd.env("RIFT_MEM", m.to_string());
    }
    if o.seed != 0 {
        cmd.env("RIFT_SEED", o.seed.to_string());
    }
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(_) => 1,
    }
}

fn cmd_run_like(rest: &[String], g: &G, sandbox: bool) -> i32 {
    let (o, _extra) = parse_run_opts(rest);
    let target = o.target.clone().unwrap_or_else(|| ".".to_string());
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !gate(&loaded, g) {
        return 1;
    }
    if o.threaded && sandbox {
        return e095(
            g.agent,
            "--threaded is not available under `rift sandbox` (sandbox runs are interpreted)",
        );
    }
    if o.native || o.threaded {
        return run_native(&loaded, &o, g);
    }
    let ctx = run_args_ctx(&o, sandbox);
    loaded_run_main(&loaded, ctx, &o, g.agent)
}

fn cmd_record(rest: &[String], g: &G) -> i32 {
    let (mut o, _extra) = parse_run_opts(rest);
    if o.out.is_none() {
        o.out = Some("trace.rlog".to_string());
    }
    let target = o.target.clone().unwrap_or_else(|| ".".to_string());
    if o.threaded {
        return e095(
            g.agent,
            "--threaded opts out of deterministic replay: recording requires the sequential par schedule",
        );
    }
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !gate(&loaded, g) {
        return 1;
    }
    let mut ctx = run_args_ctx(&o, true);
    ctx.trace_mode = 1;
    ctx.trace.clear();
    loaded_run_main(&loaded, ctx, &o, g.agent)
}

fn cmd_replay(rest: &[String], g: &G) -> i32 {
    let (o, _extra) = parse_run_opts(rest);
    if o.threaded {
        return e095(
            g.agent,
            "--threaded opts out of deterministic replay: replay is sequential by design",
        );
    }
    let trace_path = o.trace.clone().unwrap_or_else(|| "trace.rlog".to_string());
    let content = match std::fs::read_to_string(&trace_path) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("error: trace file not found: {}", trace_path);
            return 2;
        }
    };
    let target = o.target.clone().unwrap_or_else(|| ".".to_string());
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !gate(&loaded, g) {
        return 1;
    }
    let mut log: Vec<Json> = Vec::new();
    for ln in content.lines() {
        let t = ln.trim();
        if !t.is_empty() {
            if let Ok(v) = rift_interp::pyjson::py_json_loads(t) {
                log.push(v);
            }
        }
    }
    let mut ctx = run_args_ctx(&o, true);
    ctx.trace_mode = 2;
    let header: Option<Json> = match log.first() {
        Some(first) if first.get("eff").and_then(|v| v.as_str()) == Some("@prog") => {
            Some(first.clone())
        }
        _ => None,
    };
    if let Some(h) = &header {
        if let Some(seed) = h.get("seed").and_then(|v| v.as_int()) {
            ctx.seed = seed;
        }
    }
    ctx.replay_idx = if header.is_some() { 1 } else { 0 };
    ctx.replay_log = log;
    let fn_name = header
        .as_ref()
        .and_then(|h| h.get("fn"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let first_file = loaded.files.first().map(|f| f.display.clone()).unwrap_or_default();
    if let Some(fn_name) = fn_name {
        let fns = lower_cached(&loaded.checker, &cwd());
        let mut machine = Machine::new(Some(&loaded.checker.prog), fns, ctx, true);
        match machine.call(&fn_name, Vec::new()) {
            Ok(_) => {
                for line in &machine.ctx.out {
                    println!("{}", line);
                }
                0
            }
            Err(t) => {
                let out: Vec<String> = machine.ctx.out.drain(..).collect();
                for line in &out {
                    println!("{}", line);
                }
                if g.agent {
                    println!("{}", t.to_agent(&first_file));
                } else {
                    let mut s = format!("ERROR {} {}", t.code, t.msg);
                    if !t.sym.is_empty() {
                        s.push_str(&format!(" (at {})", t.sym));
                    }
                    eprintln!("{}", s);
                }
                1
            }
        }
    } else {
        loaded_run_main(&loaded, ctx, &o, g.agent)
    }
}

fn cmd_test(rest: &[String], g: &G) -> i32 {
    let (o, extra) = parse_run_opts(rest);
    let target = o.target.clone().unwrap_or_else(|| ".".to_string());
    let filter = o.filter.clone().or_else(|| extra.first().cloned());
    let mut loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !loaded.diags.is_empty() {
        emit_loaded_diags(&loaded, g.agent);
        return 1;
    }
    let root = loaded.root.clone();
    let fns = lower_cached(&loaded.checker, &root);
    let fuel = parse_int_reward(o.fuel.as_deref());
    let iterations = o
        .iterations
        .as_deref()
        .and_then(|s| s.parse::<i128>().ok())
        .unwrap_or(0);
    let workdir = cwd();
    let outcome = rift_interp::testrun::cmd_test_agent(
        &mut loaded.checker,
        fns,
        fuel,
        filter.as_deref(),
        iterations,
        &workdir,
        g.agent,
        o.blame,
    );
    if g.agent {
        for line in &outcome.lines {
            println!("{}", line);
        }
    } else {
        for r in &outcome.records {
            if r.passed {
                println!("  ok {} ({:.1}ms)", r.label, r.ms);
            } else {
                println!("FAIL {} — {}", r.label, r.failure);
                if !r.extra.is_empty() {
                    println!("     {}", r.extra);
                }
            }
        }
        println!(
            "{}/{} passed in {:.1}ms",
            outcome.passed, outcome.total, outcome.total_ms
        );
    }
    if outcome.passed == outcome.total {
        0
    } else {
        1
    }
}

// ------------------------------------------------------------------ equiv

fn equiv_human(p: &rift_interp::equiv::EquivPayload) -> String {
    let cx: Vec<String> = p.counterexample.clone().unwrap_or_default();
    match p.status.as_str() {
        "proved" => format!("proved {} == {} [tier2]", p.old, p.new),
        "equivalent" => format!(
            "equivalent {} == {} [fuzz {} trials, {} skipped]",
            p.old, p.new, p.iterations, p.skipped
        ),
        "divergent" | "refuted" => {
            let head = if p.status == "divergent" {
                format!("DIVERGENT {} != {}", p.old, p.new)
            } else {
                format!("REFUTED {} != {}", p.old, p.new)
            };
            format!(
                "{} at ({})\n  old: {}\n  new: {}",
                head,
                cx.join(", "),
                p.old_outcome.clone().unwrap_or_default(),
                p.new_outcome.clone().unwrap_or_default()
            )
        }
        _ => format!(
            "error {} == {}: {}",
            p.old,
            p.new,
            p.error.clone().unwrap_or_else(|| "unknown equiv failure".to_string())
        ),
    }
}

fn cmd_equiv(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["fuel", "iterations", "seed"]);
    let all = p.flag("all");
    let prove = p.flag("prove");
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 2,
    };
    if !loaded.diags.is_empty() {
        emit_loaded_diags(&loaded, g.agent);
        return 2;
    }
    let prog = &loaded.checker.prog;
    let mut pairs: Vec<(String, String)> = Vec::new();
    if all {
        let mut mods: Vec<&(String, FileAst)> = prog.modules.iter().collect();
        mods.sort_by(|a, b| a.0.cmp(&b.0));
        for (mod_name, file) in mods {
            for item in &file.items {
                if let Item::Fn(decl) = item {
                    for a in &decl.attrs {
                        if a.name == "equiv" {
                            let reference: Option<String> = if a.args.len() == 1 {
                                Some(a.args[0].clone())
                            } else if a.args.len() == 2 {
                                Some(format!("{}::{}", a.args[0], a.args[1]))
                            } else {
                                None
                            };
                            if let Some(reference) = reference {
                                let rq = if reference.contains("::") {
                                    reference
                                } else {
                                    format!("{}::{}", mod_name, reference)
                                };
                                pairs.push((format!("{}::{}", mod_name, decl.name), rq));
                            }
                            break;
                        }
                    }
                }
            }
        }
    } else {
        let old_s = p.pos1(1).unwrap_or_default();
        let new_s = p.pos1(2).unwrap_or_default();
        let old_q = rift_interp::equiv::resolve_qname(prog, &old_s, None);
        let new_q = rift_interp::equiv::resolve_qname(prog, &new_s, None);
        if old_q.is_none() || new_q.is_none() {
            let bad = if old_q.is_none() { &old_s } else { &new_s };
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![
                        ("status", js("error")),
                        ("error", js(&format!("equiv target '{}' not found", bad))),
                    ])
                );
            } else {
                eprintln!("error: equiv target '{}' not found", bad);
            }
            return 2;
        }
        pairs = vec![(old_q.unwrap(), new_q.unwrap())];
    }
    if pairs.is_empty() {
        if g.agent {
            println!(
                "{}",
                agent_line(vec![
                    ("status", js("error")),
                    ("error", js("no @equiv pairs found")),
                ])
            );
        } else {
            eprintln!("error: no @equiv pairs found (use --all or pass <old> <new>)");
        }
        return 2;
    }
    let fns = rift_rir::lower_program(prog, &loaded.checker);
    let mut fuel = parse_int_reward(p.val("fuel").as_deref()).unwrap_or(10_000_000);
    if fuel == 0 {
        fuel = 10_000_000;
    }
    let iterations: i128 = match p.val("iterations").and_then(|s| s.parse::<i128>().ok()) {
        Some(v) if v != 0 => v,
        _ => 200,
    };
    let seed: i64 = p
        .val("seed")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let workdir = cwd();
    let make_machine = |s: i64| -> Machine<'_> {
        let ctx = make_ctx(Some(fuel), None, false, s as i128, Some(workdir.clone()), false, 0, Vec::new());
        Machine::new(Some(prog), fns.clone(), ctx, true)
    };
    let mut worst = 0i32;
    for (old_q, new_q) in &pairs {
        let payload = rift_interp::equiv::run_equiv(
            &make_machine,
            prog,
            old_q,
            new_q,
            prove,
            iterations,
            seed,
        );
        if g.agent {
            println!("{}", payload.to_json().dumps(true));
        } else {
            println!("{}", equiv_human(&payload));
        }
        match payload.status.as_str() {
            "divergent" | "refuted" => worst = worst.max(1),
            "error" => worst = worst.max(2),
            _ => {}
        }
    }
    worst
}

// ------------------------------------------------------------------ build

fn cmd_build(rest: &[String], g: &G) -> i32 {
    let (o, _extra) = parse_run_opts(rest);
    let wasm = {
        // parse_run_opts doesn't know --wasm; re-scan bools cheaply
        rest.iter().any(|a| a == "--wasm")
    };
    let emit_c = rest.iter().any(|a| a == "--emit-c");
    let release = rest.iter().any(|a| a == "--release");
    let zipapp = rest.iter().any(|a| a == "--zipapp" || a == "--lib");
    let target = o.target.clone().unwrap_or_else(|| ".".to_string());
    let timing = std::env::var_os("RIFT_TIMING").is_some();
    let t_load = std::time::Instant::now();
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    if !gate(&loaded, g) {
        return 1;
    }
    let stem = loaded
        .files
        .first()
        .map(|f| {
            let base = std::path::Path::new(&f.display)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "app".to_string());
            match base.rfind('.') {
                Some(p) => base[..p].to_string(),
                None => base,
            }
        })
        .unwrap_or_else(|| "app".to_string());
    let out = o.out.clone().unwrap_or(stem);
    if zipapp {
        // cli.cmd_build --zipapp/--lib: self-contained Python zipapp
        let sources: Vec<(String, String, String)> = loaded
            .files
            .iter()
            .map(|f| (f.display.clone(), f.module.clone(), f.source.clone()))
            .collect();
        let bytes = zipapp::build_zipapp_bytes(&sources);
        if let Err(e) = std::fs::write(&out, &bytes) {
            eprintln!("error: {}", e);
            return 1;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755));
        }
        println!("built {} (self-contained rift executable, zipapp)", out);
        return 0;
    }
    let link_args = link_args_of(&o);
    if wasm && o.threaded {
        return e095(g.agent, "threaded par not supported on wasm32-wasi");
    }
    if wasm && !link_args.is_empty() {
        return e095(g.agent, "--link-obj/--link are native-only (not supported for --wasm)");
    }
    let prog = &loaded.checker.prog;
    let fns = lower_cached(&loaded.checker, &loaded.root);
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let entry = match find_main(prog, prefer.as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("error: no fn main() found (native/wasm builds need an entry point)");
            return 1;
        }
    };
    // Tier-2 block (mirrors cli.cmd_build / cgenbuild driver).
    let mut total_syms: HashSet<String> = HashSet::new();
    let mut marked: HashSet<String> = HashSet::new();
    for (q, sig) in &prog.fns {
        if let Some(d) = &sig.decl {
            let is_total = d.attrs.iter().any(|a| a.name == "total");
            let is_verify = d.attrs.iter().any(|a| a.name == "verify");
            if is_total {
                total_syms.insert(q.clone());
            }
            if is_total || is_verify {
                marked.insert(q.clone());
            }
        }
    }
    let mut proven: HashSet<String> = HashSet::new();
    let mut total_fns: HashSet<String> = HashSet::new();
    if !marked.is_empty() {
        for r in rift_interp::prove::proven_results(prog) {
            if r.status == "proved" {
                proven.insert(r.symbol.clone());
            }
            if r.total == "proved" {
                total_fns.insert(r.symbol.clone());
            } else if total_syms.contains(&r.symbol)
                && (r.total == "refuted" || r.total == "failed")
            {
                let msg = format!(
                    "@total termination not proved for {} ({}); fix the variant or remove @total",
                    r.symbol, r.total
                );
                if g.agent {
                    println!(
                        "{}",
                        agent_line(vec![
                            ("id", js("E221")),
                            ("sym", js(&r.symbol)),
                            ("msg", js(&msg)),
                        ])
                    );
                } else {
                    eprintln!("error: E221 {}", msg);
                }
                return 1;
            }
        }
        if proven.is_empty() && total_fns.is_empty() && release {
            eprintln!("note: --release: no Tier-2 proofs available; metering elided, arithmetic checks kept");
        }
    }
    let t_cg = std::time::Instant::now();
    let csrc = match rift_cgen::generate_c_ex(
        prog,
        &fns,
        &entry,
        o.threaded,
        release,
        &proven,
        &total_fns,
        proc_grant_of(&o.allow),
    ) {
        Ok(s) => s,
        Err(e) => return e300(g.agent, &e.0),
    };
    if timing {
        eprintln!(
            "RIFTTIMING load_ms={:.1} cgen_ms={:.1}",
            load_ms,
            t_cg.elapsed().as_secs_f64() * 1000.0
        );
    }
    let uses_db_c = csrc.contains("sqlite3_open_v2");
    if emit_c {
        let c_out = if out.ends_with(".c") {
            out.clone()
        } else {
            format!("{}.c", out)
        };
        if let Err(e) = std::fs::write(&c_out, &csrc) {
            eprintln!("error: {}", e);
            return 1;
        }
        println!("built {} (C source via RIR -> C)", c_out);
        return 0;
    }
    if wasm {
        if uses_db_c {
            return e300(
                g.agent,
                "E300: std/db is not available on the wasi target (system sqlite3 is required)",
            );
        }
        let wasm_out = if out.ends_with(".wasm") {
            out.clone()
        } else {
            format!("{}.wasm", out)
        };
        if let Err(e) = rift_cgen::compile_c(&csrc, &wasm_out, "wasi", &[], false, release) {
            return e300(g.agent, &e.0);
        }
        let mut syms: Vec<&String> = fns.iter().map(|(k, _)| k).collect();
        syms.sort();
        let manifest = obj(vec![
            ("component", js("rift/v0.1")),
            ("target", js("wasm32-wasi")),
            ("entry", js(&entry)),
            (
                "symbols",
                Json::Array(syms.iter().map(|s| js(s)).collect()),
            ),
        ]);
        let _ = std::fs::write(format!("{}.json", wasm_out), manifest.dumps(true));
        println!("built {} (WASI module, entry {})", wasm_out, entry);
        return 0;
    }
    let mut link_args = link_args;
    if uses_db_c && !link_args.iter().any(|a| a.contains("sqlite3")) {
        link_args.push("-lsqlite3".to_string());
    }
    let exe_out = exe_path(&out);
    if let Err(e) =
        rift_cgen::compile_c(&csrc, &exe_out, "native", &link_args, o.threaded, release)
    {
        return e300(g.agent, &e.0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&exe_out, std::fs::Permissions::from_mode(0o755));
    }
    println!(
        "built {} (native binary via RIR -> C -> gcc{})",
        exe_out,
        if release { ", release profile" } else { "" }
    );
    let _ = std::io::stdout().flush();
    0
}

// ------------------------------------------------------------------ fmt / map / slice / patch / impact

fn fmt_source_err(display: &str, e: &SourceError) -> String {
    let sp = e.span();
    format!("{}:{}:{}: {} {}", display, sp.line, sp.col, e.code(), e.msg())
}

fn cmd_fmt(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &[]);
    let check = p.flag("check");
    let stdout_flag = p.flag("stdout");
    let targets: Vec<String> = if p.pos.is_empty() {
        vec![".".to_string()]
    } else {
        p.pos.clone()
    };
    let mut changed: Vec<String> = Vec::new();
    let mut rc = 0i32;
    for tgt in &targets {
        if tgt == "-" {
            let mut src = String::new();
            let _ = std::io::stdin().read_to_string(&mut src);
            match format_source(&src, "main") {
                Ok(formatted) => {
                    print!("{}", formatted);
                    let _ = std::io::stdout().flush();
                }
                Err(e) => {
                    eprintln!("{}", fmt_source_err("-", &e));
                    rc = 1;
                }
            }
            continue;
        }
        let files = match discover_files(tgt) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("error: {}", e);
                rc = 1;
                continue;
            }
        };
        for f in &files {
            let formatted = match format_source(&f.source, &f.module) {
                Ok(x) => x,
                Err(e) => {
                    eprintln!("{}", fmt_source_err(&f.display, &e));
                    rc = 1;
                    continue;
                }
            };
            if formatted != f.source {
                changed.push(f.display.clone());
                if check {
                    rc = 1;
                } else if let Some(abspath) = &f.abspath {
                    if let Err(e) = std::fs::write(abspath, &formatted) {
                        eprintln!("error: {}", e);
                        rc = 1;
                    }
                }
                if stdout_flag {
                    print!("{}", formatted);
                    let _ = std::io::stdout().flush();
                }
            }
        }
    }
    if g.agent {
        println!(
            "{}",
            agent_line(vec![(
                "formatted",
                Json::Array(changed.iter().map(|c| js(c)).collect()),
            )])
        );
    } else {
        for c in &changed {
            println!("fmt {}", c);
        }
        if changed.is_empty() {
            println!("already canonical");
        }
    }
    rc
}

/// Python `[Errno N] ...: 'path'` rendering of an OSError.
fn python_os_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(errno) => {
            let what = match errno {
                1 => "Operation not permitted",
                2 => "No such file or directory",
                13 => "Permission denied",
                20 => "Not a directory",
                21 => "Is a directory",
                17 => "File exists",
                28 => "No space left on device",
                _ => "I/O error",
            };
            format!("[Errno {}] {}: '{}'", errno, what, path)
        }
        None => format!("{}", e),
    }
}

fn cmd_tools(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["format"]);
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !gate(&loaded, g) {
        return 1;
    }
    let tools = mcp::public_tools(&mcp::build_tools(&loaded.checker.prog));
    let fmt = p
        .val("format")
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "mcp".to_string());
    let field = |t: &Json, key: &str| t.get(key).cloned().unwrap_or(Json::Null);
    let desc = |t: &Json| {
        t.get("description")
            .cloned()
            .unwrap_or_else(|| js(""))
    };
    let out: Json = match fmt.as_str() {
        "jsonschema" => Json::Array(
            tools
                .iter()
                .map(|t| {
                    obj(vec![
                        ("name", field(t, "name")),
                        ("description", desc(t)),
                        ("parameters", field(t, "inputSchema")),
                    ])
                })
                .collect(),
        ),
        "openai" => Json::Array(
            tools
                .iter()
                .map(|t| {
                    obj(vec![
                        ("type", js("function")),
                        (
                            "function",
                            obj(vec![
                                ("name", field(t, "name")),
                                ("description", desc(t)),
                                ("parameters", field(t, "inputSchema")),
                            ]),
                        ),
                    ])
                })
                .collect(),
        ),
        "anthropic" => Json::Array(
            tools
                .iter()
                .map(|t| {
                    obj(vec![
                        ("name", field(t, "name")),
                        ("description", desc(t)),
                        ("input_schema", field(t, "inputSchema")),
                    ])
                })
                .collect(),
        ),
        _ => obj(vec![("tools", Json::Array(tools))]),
    };
    println!("{}", out.dumps(false));
    0
}

fn cmd_mcp(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &[]);
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
    let loaded = match load_or_report(&target, g) {
        Some(l) => l,
        None => return 1,
    };
    if !gate(&loaded, g) {
        return 1;
    }
    if p.bools.contains("schema") {
        let tools = mcp::public_tools(&mcp::build_tools(&loaded.checker.prog));
        let doc = obj(vec![("tools", Json::Array(tools))]);
        println!("{}", mcp::dumps_indent2(&doc));
        return 0;
    }
    let fns = lower_cached(&loaded.checker, &loaded.root);
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    mcp::serve_stdio(&loaded.checker.prog, &fns, &mut out, &mut input)
}

fn cmd_bindgen(rest: &[String], _g: &G) -> i32 {
    let p = P::parse(rest, &[]);
    let path = match p.pos1(0) {
        Some(h) => h,
        None => {
            eprintln!("usage: rift bindgen <header.h> [-o out]");
            return 2;
        }
    };
    let text = match std::fs::read(&path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            eprintln!(
                "error: bindgen: cannot read {}: {}",
                path,
                python_os_error(&e, &path)
            );
            return 1;
        }
    };
    let base = std::path::Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let out_text = bindgen::bindgen_header(&text, &base);
    match p.val("out") {
        Some(dest) => {
            if let Err(e) = std::fs::write(&dest, &out_text) {
                eprintln!(
                    "error: bindgen: cannot write {}: {}",
                    dest,
                    python_os_error(&e, &dest)
                );
                return 1;
            }
            println!("wrote {} (rift bindgen)", dest);
        }
        None => print!("{}", out_text),
    }
    0
}

fn cmd_migrate(rest: &[String], _g: &G) -> i32 {
    let p = P::parse(rest, &["to"]);
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
    let to_v = p
        .val("to")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "0.2.0".to_string());
    let apply = p.bools.contains("apply");
    let files = match discover_files(&target) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    let mut changed_files = 0usize;
    let mut total = 0usize;
    for f in &files {
        let (new_src, n) = migrate::migrate_source(&f.source, &to_v);
        if n > 0 {
            if let Some(abspath) = &f.abspath {
                total += n;
                changed_files += 1;
                if apply {
                    if let Err(e) = std::fs::write(abspath, &new_src) {
                        eprintln!("error: {}", e);
                        return 1;
                    }
                }
            }
        }
    }
    println!(
        "migrate to {}: {} replacement(s) in {} file(s){}",
        to_v,
        total,
        changed_files,
        if apply { "" } else { " (dry run; pass --apply)" }
    );
    0
}

fn cmd_import(rest: &[String], ts: bool) -> i32 {
    let p = P::parse(rest, &[]);
    let file = match p.pos1(0) {
        Some(f) => f,
        None => {
            eprintln!(
                "usage: rift import-{} <file> [-o out]",
                if ts { "ts" } else { "py" }
            );
            return 2;
        }
    };
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {}", python_os_error(&e, &file));
            return 1;
        }
    };
    let out = if ts {
        migrate::import_ts(&text)
    } else {
        match migrate::import_py(&text) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("error: {}", e);
                return 1;
            }
        }
    };
    match p.val("out") {
        Some(dest) => {
            if let Err(e) = std::fs::write(&dest, &out) {
                eprintln!("error: {}", e);
                return 1;
            }
            println!("wrote {}", dest);
        }
        None => print!("{}", out),
    }
    0
}

fn cmd_map(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["level", "module", "query"]);
    let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
    let store = match store_for(&target) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    let level = p.val("level").unwrap_or_else(|| "full".to_string());
    for ln in store.map_lines(p.val("module").as_deref(), p.val("query").as_deref(), &level) {
        println!("{}", ln);
    }
    let _ = g;
    0
}

fn cmd_slice(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &[]);
    let symbol = match p.pos1(0) {
        Some(s) => s,
        None => {
            eprintln!("usage: rift slice <symbol> [target]");
            return 2;
        }
    };
    let target = p.pos1(1).unwrap_or_else(|| ".".to_string());
    let store = match store_for(&target) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    match store.slice(&symbol) {
        Ok(text) => {
            print!("{}", text);
            let _ = std::io::stdout().flush();
            0
        }
        Err(rift_core::store::StoreError(msg)) => {
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![("id", js("E091")), ("msg", js(&msg))])
                );
            } else {
                eprintln!("error: {}", py_str_repr(&msg));
            }
            1
        }
    }
}

fn cmd_impact(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &[]);
    let symbol = match p.pos1(0) {
        Some(s) => s,
        None => {
            eprintln!("usage: rift impact <symbol> [target]");
            return 2;
        }
    };
    let target = p.pos1(1).unwrap_or_else(|| ".".to_string());
    let dev = riftd::devmcp::DevMcp::new(&target, None);
    let args = obj(vec![("symbol", js(&symbol)), ("target", js(&target))]);
    match dev.call("rift_impact", &args) {
        Ok(v) => {
            if matches!(v.get("ok"), Some(Json::Bool(false))) {
                let msg = v
                    .get("msg")
                    .and_then(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
                if g.agent {
                    println!(
                        "{}",
                        agent_line(vec![("id", js("E091")), ("msg", js(&msg))])
                    );
                } else {
                    eprintln!("{}", msg);
                }
                return 1;
            }
            if g.agent {
                println!("{}", v.dumps(true));
            } else {
                let sym = v.get("symbol").and_then(|s| s.as_str()).unwrap_or(&symbol);
                println!("{}:", sym);
                for group in ["direct", "transitive", "affected_tests"] {
                    if let Some(Json::Array(items)) = v.get(group) {
                        for it in items {
                            if let Some(s) = it.as_str() {
                                println!("  {}: {}", group, s);
                            }
                        }
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn cmd_patch(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["expect-hash", "from"]);
    let symbol = match p.pos1(0) {
        Some(s) => s,
        None => {
            eprintln!("usage: rift patch <symbol> [target] [--expect-hash H] [--from FILE]");
            return 2;
        }
    };
    let target = p.pos1(1).unwrap_or_else(|| ".".to_string());
    let from_file = p.val("from");
    let new_src = match &from_file {
        Some(f) if f != "-" => match std::fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: {}", e);
                return 1;
            }
        },
        _ => {
            let mut s = String::new();
            let _ = std::io::stdin().read_to_string(&mut s);
            s
        }
    };
    let verify = p.flag("verify");
    let expect_hash = p.val("expect-hash");
    let mut store = match store_for(&target) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    match store.patch(&symbol, &new_src, expect_hash.as_deref(), !verify) {
        Err(PatchError::Key(m)) => {
            if g.agent {
                println!("{}", agent_line(vec![("id", js("E090")), ("msg", js(&m))]));
            } else {
                eprintln!("error: {}", py_str_repr(&m));
            }
            1
        }
        Err(PatchError::Lex(e)) => {
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![("id", js(&e.code)), ("msg", js(&e.msg))])
                );
            } else {
                eprintln!("error: {} {}", e.code, e.msg);
            }
            1
        }
        Err(PatchError::Io(m)) => {
            if g.agent {
                println!("{}", agent_line(vec![("id", js("E000")), ("msg", js(&m))]));
            } else {
                eprintln!("error: {}", m);
            }
            1
        }
        Ok(new_hash) => {
            if verify {
                let item = match store.resolve(&symbol) {
                    Some(i) => (i.module.clone(), i.file.clone(), i.abspath.clone()),
                    None => {
                        eprintln!("error: {}", py_str_repr(&format!("E091: symbol '{}' not found", symbol)));
                        return 1;
                    }
                };
                let updated = store.files.get(&item.2).cloned().unwrap_or_default();
                let fast = match dialect::parse_source_dialect(&updated, &item.0, &item.1) {
                    Ok(f) => f,
                    Err(e) => {
                        let sp = e.span();
                        if g.agent {
                            println!(
                                "{}",
                                agent_line(vec![
                                    ("id", js(e.code())),
                                    ("loc", js(&format!("{}:{}:{}", item.1, sp.line, sp.col))),
                                    ("msg", js(e.msg())),
                                ])
                            );
                        } else {
                            eprintln!(
                                "{}:{}:{}: {} {}",
                                item.1,
                                sp.line,
                                sp.col,
                                e.code(),
                                e.msg()
                            );
                        }
                        return 1;
                    }
                };
                let mut checker = prepare_program(&mut vec![(item.0.clone(), fast)]);
                let vdiags = checker.check_program();
                if !vdiags.is_empty() {
                    let filemap = vec![(item.0.clone(), item.1.clone())];
                    for line in emit_diags(&vdiags, &filemap, g.agent) {
                        if g.agent {
                            println!("{}", line);
                        } else {
                            eprintln!("{}", line);
                        }
                    }
                    return 1;
                }
                if let Err(e) = std::fs::write(&item.2, &updated) {
                    eprintln!("error: {}", e);
                    return 1;
                }
            }
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![("patched", js(&symbol)), ("hash", js(&new_hash))])
                );
            } else {
                println!("patched {} -> {}", symbol, new_hash);
            }
            0
        }
    }
}

/// v0.5: `rift refactor rename <symbol> <new-name> [target]
/// [--dry-run] [--no-verify]`. Mechanical whole-program rename
/// (declaration + same-module bare refs + qualified refs + bare
/// refs in modules without their own same-named symbol). Writes
/// the touched files, then re-checks the whole program from disk
/// and restores the originals on any diagnostic (or for
/// --dry-run after a clean check). Mirrors the dev-mcp
/// `rift_refactor` tool (which verifies in memory).
fn cmd_refactor(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["position"]);
    let usage = "usage: rift refactor rename <symbol> <new-name> [target] [--dry-run] [--no-verify] | add-param <symbol> '<name: Type>' <default-expr> [target] [--position start|end] [--dry-run] [--no-verify] | change-ret <symbol> <new-ret-type> [target] [--dry-run] [--no-verify]";
    let op = match p.pos1(0).as_deref() {
        Some(o @ ("rename" | "add-param" | "change-ret")) => o.to_string(),
        _ => {
            eprintln!("{}", usage);
            return 2;
        }
    };
    let symbol = match p.pos1(1) {
        Some(s) => s,
        None => {
            eprintln!("{}", usage);
            return 2;
        }
    };
    // Op-specific positionals (target last in each form).
    let (new_name, param_decl, default_expr, new_ret, target) = match op.as_str() {
        "add-param" => {
            let pd = match p.pos1(2) {
                Some(s) => s,
                None => {
                    eprintln!("{}", usage);
                    return 2;
                }
            };
            let de = match p.pos1(3) {
                Some(s) => s,
                None => {
                    eprintln!("{}", usage);
                    return 2;
                }
            };
            (
                String::new(),
                pd,
                de,
                String::new(),
                p.pos1(4).unwrap_or_else(|| ".".to_string()),
            )
        }
        "change-ret" => {
            let nr = match p.pos1(2) {
                Some(s) => s,
                None => {
                    eprintln!("{}", usage);
                    return 2;
                }
            };
            (
                String::new(),
                String::new(),
                String::new(),
                nr,
                p.pos1(3).unwrap_or_else(|| ".".to_string()),
            )
        }
        _ => {
            let nn = match p.pos1(2) {
                Some(s) => s,
                None => {
                    eprintln!("{}", usage);
                    return 2;
                }
            };
            (
                nn,
                String::new(),
                String::new(),
                String::new(),
                p.pos1(3).unwrap_or_else(|| ".".to_string()),
            )
        }
    };
    let position = p.val("position").unwrap_or_else(|| "end".to_string());
    let verb_key = match op.as_str() {
        "add-param" => "param_added",
        "change-ret" => "ret_changed",
        _ => "renamed",
    };
    let dry_run = p.flag("dry-run");
    let no_verify = p.flag("no-verify");
    let fail090 = |msg: &str| -> i32 {
        if g.agent {
            println!(
                "{}",
                agent_line(vec![("id", js("E090")), ("msg", js(msg))])
            );
        } else {
            eprintln!("error: {}", msg);
        }
        1
    };
    if op == "rename" && !rift_core::refactor::valid_new_name(&new_name) {
        return fail090(&format!("'{}' is not a valid identifier", new_name));
    }
    let store = match store_for(&target) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    let item = match store.resolve(&symbol) {
        Some(it) => it.clone(),
        None => {
            let msg = format!("E091: symbol '{}' not found", symbol);
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![("id", js("E091")), ("msg", js(&msg))])
                );
                return 1;
            }
            eprintln!("error: {}", msg);
            return 1;
        }
    };
    if op != "rename" {
        if item.kind != "fn" {
            return fail090(&format!(
                "rift_refactor {} applies to fn symbols, not '{}' ({})",
                op, symbol, item.kind
            ));
        }
    } else if !matches!(item.kind.as_str(), "fn" | "type" | "enum") {
        return fail090(&format!(
            "rift_refactor renames fn/type/enum symbols, not '{}' ({})",
            symbol, item.kind
        ));
    }
    let new_qname = if op == "rename" {
        format!("{}::{}", item.module, new_name)
    } else {
        item.symbol.clone()
    };
    if op == "rename" && store.resolve(&new_qname).is_some() {
        return fail090(&format!("symbol '{}' already exists", new_qname));
    }
    let mut meta: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut defining: std::collections::HashSet<String> = std::collections::HashSet::new();
    for it in &store.items {
        meta.insert(
            it.abspath.clone(),
            (it.module.clone(), it.file.clone()),
        );
        if it.name == item.name && matches!(it.kind.as_str(), "fn" | "type" | "enum") {
            defining.insert(it.module.clone());
        }
    }
    let mut files: Vec<rift_core::refactor::RenameFile> = Vec::new();
    for (ap, text) in &store.files {
        if let Some((module, _)) = meta.get(ap) {
            files.push(rift_core::refactor::RenameFile {
                module: module.clone(),
                abspath: ap.clone(),
                src: text.clone(),
            });
        }
    }
    let plan = match op.as_str() {
        "add-param" => rift_core::refactor::plan_add_param(
            &files,
            &item.module,
            &item.name,
            &param_decl,
            &default_expr,
            &position,
            &defining,
        ),
        "change-ret" => rift_core::refactor::plan_change_ret(
            &files,
            &item.module,
            &item.name,
            &new_ret,
        ),
        _ => rift_core::refactor::plan_rename(
            &files,
            &item.module,
            &item.name,
            &new_name,
            &defining,
        ),
    };
    let plan = match plan {
        Ok(pl) => pl,
        Err(m) => return fail090(&m),
    };
    let backups: Vec<(String, String)> = plan
        .new_srcs
        .iter()
        .map(|(ap, _)| {
            (
                ap.clone(),
                store.files.get(ap).cloned().unwrap_or_default(),
            )
        })
        .collect();
    let restore = |backups: &[(String, String)]| {
        for (ap, text) in backups {
            let _ = std::fs::write(ap, text);
        }
    };
    for (ap, text) in &plan.new_srcs {
        if let Err(e) = std::fs::write(ap, text) {
            restore(&backups);
            eprintln!("error: {}", e);
            return 1;
        }
    }
    let mut verified = true;
    if !no_verify {
        match load_program(&target) {
            Ok(loaded) => {
                let filemap = loaded.filemap.clone();
                let mut chk = loaded.checker;
                let vdiags = chk.check_program();
                if !vdiags.is_empty() {
                    verified = false;
                    for line in emit_diags(&vdiags, &filemap, g.agent) {
                        if g.agent {
                            println!("{}", line);
                        } else {
                            eprintln!("{}", line);
                        }
                    }
                }
            }
            Err(e) => {
                verified = false;
                eprintln!("error: {}", e.py_str());
            }
        }
    }
    if dry_run || !verified {
        restore(&backups);
    }
    if !verified {
        if g.agent {
            println!(
                "{}",
                agent_line(vec![
                    ("ok", Json::Bool(false)),
                    (verb_key, js(&item.symbol)),
                    ("to", js(&new_qname)),
                ])
            );
        }
        return 1;
    }
    let touched_disp: Vec<Json> = plan
        .new_srcs
        .iter()
        .map(|(ap, _)| {
            js(meta
                .get(ap)
                .map(|(_, d)| d.as_str())
                .unwrap_or(ap.as_str()))
        })
        .collect();
    if g.agent {
        let mut pairs: Vec<(&str, Json)> = vec![
            ("ok", Json::Bool(true)),
            (verb_key, js(&item.symbol)),
            ("to", js(&new_qname)),
            ("files", Json::Array(touched_disp)),
            ("edits", Json::Int(plan.edit_count as i128)),
        ];
        if dry_run {
            pairs.push(("dry_run", Json::Bool(true)));
        }
        println!("{}", agent_line(pairs));
    } else if dry_run {
        match op.as_str() {
            "add-param" => println!(
                "would add param '{}' to {} ({} edits in {} file(s), dry run)",
                param_decl,
                item.symbol,
                plan.edit_count,
                plan.new_srcs.len()
            ),
            "change-ret" => println!(
                "would change return type of {} to {} ({} edits in {} file(s), dry run)",
                item.symbol,
                new_ret,
                plan.edit_count,
                plan.new_srcs.len()
            ),
            _ => println!(
                "would rename {} -> {} ({} edits in {} file(s), dry run)",
                item.symbol,
                new_qname,
                plan.edit_count,
                plan.new_srcs.len()
            ),
        }
    } else {
        match op.as_str() {
            "add-param" => println!(
                "added param '{}' to {} ({} edits in {} file(s))",
                param_decl,
                item.symbol,
                plan.edit_count,
                plan.new_srcs.len()
            ),
            "change-ret" => println!(
                "changed return type of {} to {} ({} edits in {} file(s))",
                item.symbol,
                new_ret,
                plan.edit_count,
                plan.new_srcs.len()
            ),
            _ => println!(
                "renamed {} -> {} ({} edits in {} file(s))",
                item.symbol,
                new_qname,
                plan.edit_count,
                plan.new_srcs.len()
            ),
        }
    }
    0
}

// ------------------------------------------------------------------ mutate

fn json_get_str(v: &Json, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn json_get_int(v: &Json, k: &str) -> i128 {
    v.get(k).and_then(|x| x.as_int()).unwrap_or(0)
}

fn cmd_mutate(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["max-mutants"]);
    let symbol = p.pos1(0);
    let target = p.pos1(1).unwrap_or_else(|| ".".to_string());
    let max_mutants: i64 = match p.val("max-mutants").and_then(|s| s.parse::<i64>().ok()) {
        Some(v) if v != 0 => v,
        _ => 20,
    };
    match rift_interp::mutate::run_mutation(&target, symbol.as_deref(), max_mutants) {
        Err(rift_interp::mutate::MutError::Key(m)) => {
            let msg = py_str_repr(&m).trim_matches('\'').to_string();
            if g.agent {
                println!("{}", agent_line(vec![("id", js("E091")), ("msg", js(&msg))]));
            } else {
                eprintln!("error: {}", msg);
            }
            1
        }
        Err(rift_interp::mutate::MutError::Value(m)) => {
            if g.agent {
                println!("{}", agent_line(vec![("id", js("E000")), ("msg", js(&m))]));
            } else {
                eprintln!("error: {}", m);
            }
            1
        }
        Ok(result) => {
            if g.agent {
                println!("{}", result.dumps(false));
            } else {
                let survived: Vec<Json> = match result.get("survived") {
                    Some(Json::Array(a)) => a.clone(),
                    _ => Vec::new(),
                };
                println!(
                    "mutants: {}/{} killed, {} survived (symbol {})",
                    json_get_int(&result, "killed"),
                    json_get_int(&result, "total"),
                    survived.len(),
                    json_get_str(&result, "symbol")
                );
                for s in &survived {
                    println!(
                        "  survived {}:{}: {} -> {} ({})",
                        json_get_str(s, "symbol"),
                        json_get_int(s, "line"),
                        py_str_repr(&json_get_str(s, "orig")),
                        py_str_repr(&json_get_str(s, "mut")),
                        json_get_str(s, "op")
                    );
                }
            }
            if matches!(result.get("ok"), Some(Json::Bool(true))) {
                0
            } else {
                1
            }
        }
    }
}

// ------------------------------------------------------------------ eval / init / spec

fn cmd_eval(rest: &[String], g: &G) -> i32 {
    let p = P::parse(rest, &["fuel"]);
    let src = p.pos.join(" ");
    let fuel_opt = parse_int_reward(p.val("fuel").as_deref());
    let program = if !src.contains("fn ") && !src.contains("test ") {
        format!("fn main() !IO:\n  print({})\n", src)
    } else {
        src.clone()
    };
    let fast = match dialect::parse_source_dialect(&program, "eval", "eval.rf") {
        Ok(f) => f,
        Err(e) => {
            let sp = e.span();
            if g.agent {
                println!(
                    "{}",
                    agent_line(vec![
                        ("id", js(e.code())),
                        ("loc", js(&format!("eval.rf:{}:{}", sp.line, sp.col))),
                        ("msg", js(e.msg())),
                    ])
                );
            } else {
                eprintln!("eval.rf:{}:{}: {} {}", sp.line, sp.col, e.code(), e.msg());
            }
            return 1;
        }
    };
    let mut checker = prepare_program(&mut vec![("eval".to_string(), fast)]);
    let diags = checker.check_program();
    if !diags.is_empty() {
        let filemap = vec![("eval".to_string(), "eval.rf".to_string())];
        for line in emit_diags(&diags, &filemap, g.agent) {
            if g.agent {
                println!("{}", line);
            } else {
                eprintln!("{}", line);
            }
        }
        return 1;
    }
    let fuel = fuel_opt.filter(|f| *f != 0).unwrap_or(10_000_000);
    let ctx = make_ctx(Some(fuel), None, true, 0, Some(cwd()), false, 0, Vec::new());
    run_main_core(
        &checker.prog,
        &checker,
        &cwd(),
        Some("eval"),
        "eval.rf",
        ctx,
        None,
        g.agent,
    )
}

fn cmd_init(rest: &[String]) -> i32 {
    let p = P::parse(rest, &[]);
    let dest = p.pos1(0).unwrap_or_else(|| ".".to_string());
    if let Err(e) = std::fs::create_dir_all(&dest) {
        eprintln!("error: {}", e);
        return 1;
    }
    let main_rf = "fn fib(n: u64) -> u64:\n  if n < 2:\n    ret n\n  ret fib(n - 1) + fib(n - 2)\n\nfn main() !IO:\n  print(fib(10))\n  print(\"hello from RIFT\")\n\ntest \"fib(10) == 55\":\n  assert fib(10) == 55\n";
    let manifest = "# rift.rf — project manifest (valid RIFT; parsed by the toolchain)\n# app: \"app\"\n# target: \"native\"\n# caps: [!IO, !FS]\n";
    for (name, text) in [("main.rf", main_rf), ("rift.rf", manifest)] {
        let path = std::path::Path::new(&dest).join(name);
        if !path.exists() {
            if let Err(e) = std::fs::write(&path, text) {
                eprintln!("error: {}", e);
                return 1;
            }
        }
    }
    println!("initialized RIFT project in {} (main.rf, rift.rf)", dest);
    0
}

fn cmd_spec() -> i32 {
    print!("{}", SPEC_COMPACT);
    if !SPEC_COMPACT.ends_with('\n') {
        println!();
    }
    let _ = std::io::stdout().flush();
    0
}

// ------------------------------------------------------------------ usage / main

fn usage() -> String {
    format!(
        "RIFT programming language CLI (native binary, v{})\n\n\
usage: rift [--agent] [--lock-spec] <command> [args]\n\n\
commands:\n\
  init [dir]                       scaffold main.rf + rift.rf\n\
  check [target] [--prove [--emit-smt]] [--fix [--dry-run]] [--no-daemon]\n\
                                     Tier-0 check (auto-daemonized); --prove adds Tier-2\n\
  run [target] [--native|--threaded] [--link-obj F]... [--link L]... [--fuel N] [--mem N] [--seed N] [--allow fs:PATH|net]\n\
  sandbox [target]                 run interpreted in the sandbox\n\
  record [target] [--out trace.rlog]\n\
  replay [target] [--trace trace.rlog]\n\
  test [target] [filter] [--fuel N] [--iterations N]\n\
  equiv [target] <old> <new> [--all] [--prove] [--fuel N] [--iterations N] [--seed N]\n\
  build [target] [-o out] [--release] [--wasm] [--threaded] [--link-obj F]... [--link L]... [--zipapp|--lib]\n\
  fmt [files...] [--check] [--stdout]  (`-` formats stdin)\n\
  map [target] [--level full|modules] [--module M] [--query Q]\n\
  impact <symbol> [target]\n\
  slice <symbol> [target]\n\
  patch <symbol> [target] [--expect-hash H] [--from FILE] [--verify]\n\
  mutate [symbol] [target] [--max-mutants N]\n\
  eval [--fuel N] <source...>\n\
  spec                             compact spec for agents\n\
  daemon <socket> [target]         dev-mcp socket server (auto-daemonized by check)\n\
  dev-mcp [target]                 dev-mcp tools over MCP stdio
  tools [target] [--format mcp|openai|anthropic|jsonschema]
                                     export @tool fns for an agent SDK
  mcp [target] [--schema]            @tool MCP server over stdio (--schema prints the tools JSON)
  bindgen <header.h> [-o out]        C header -> extern fn declarations
  migrate [target] [--to V] [--apply]
                                     0.2.0 scaffolding migration (dry run by default)
  import-py <file.py> [-o out]       Python subset -> RIFT scaffold
  import-ts <file.ts> [-o out]       TypeScript subset -> RIFT scaffold\n\
  --version                        print version\n\n\
global: --agent (or RIFT_AGENT=1) NDJSON diagnostics; --lock-spec refuses\n\
locked req/ens/@total/@verify/@equiv header changes (E092).\n\
",
        VERSION
    )
}

fn real_main() -> i32 {
    let argv: Vec<String> = std::env::args().collect();
    let mut agent = std::env::var("RIFT_AGENT").map(|v| v == "1").unwrap_or(false);
    let mut lock_spec = std::env::var("RIFT_LOCK_SPEC").map(|v| v == "1").unwrap_or(false);
    let mut python_sock: Option<String> = std::env::var("RIFT_PYTHON_DAEMON_SOCK")
        .ok()
        .filter(|s| !s.is_empty());
    let mut args: Vec<String> = Vec::new();
    let mut i = 1;
    while i < argv.len() {
        let a = &argv[i];
        if a == "--agent" {
            agent = true;
        } else if a == "--lock-spec" {
            lock_spec = true;
        } else if a == "--python-sock" && i + 1 < argv.len() {
            python_sock = Some(argv[i + 1].clone());
            i += 1;
        } else if let Some(v) = a.strip_prefix("--python-sock=") {
            python_sock = Some(v.to_string());
        } else {
            args.push(a.clone());
        }
        i += 1;
    }
    let g = G {
        agent,
        lock_spec,
        python_sock,
    };
    if args.is_empty() {
        println!("{}", usage());
        return 0;
    }
    if args[0] == "--version" || args[0] == "-V" || args[0] == "version" {
        println!("rift {}", VERSION);
        return 0;
    }
    if args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        println!("{}", usage());
        return 0;
    }
    let cmd = args[0].clone();
    let rest: &[String] = &args[1..];
    match cmd.as_str() {
        "init" => cmd_init(rest),
        "check" => cmd_check(rest, &g),
        "prove" => {
            let mut r: Vec<String> = vec!["--prove".to_string()];
            r.extend(rest.iter().cloned());
            cmd_check(&r, &g)
        }
        "run" => cmd_run_like(rest, &g, false),
        "sandbox" => cmd_run_like(rest, &g, true),
        "record" => cmd_record(rest, &g),
        "replay" => cmd_replay(rest, &g),
        "test" => cmd_test(rest, &g),
        "equiv" => cmd_equiv(rest, &g),
        "build" => cmd_build(rest, &g),
        "fmt" => cmd_fmt(rest, &g),
        "map" => cmd_map(rest, &g),
        "impact" => cmd_impact(rest, &g),
        "slice" => cmd_slice(rest, &g),
        "patch" => cmd_patch(rest, &g),
        "refactor" => cmd_refactor(rest, &g),
        "mutate" => cmd_mutate(rest, &g),
        "eval" => cmd_eval(rest, &g),
        "spec" => cmd_spec(),
        "tools" => cmd_tools(rest, &g),
        "mcp" => cmd_mcp(rest, &g),
        "bindgen" => cmd_bindgen(rest, &g),
        "migrate" => cmd_migrate(rest, &g),
        "import-py" => cmd_import(rest, false),
        "import-ts" => cmd_import(rest, true),
        "daemon" => {
            let p = P::parse(rest, &[]);
            match p.pos1(0) {
                Some(sock) => {
                    let target = p.pos1(1).unwrap_or_else(|| ".".to_string());
                    riftd::server::serve_daemon(&sock, &target, g.python_sock.clone())
                }
                None => {
                    eprintln!("usage: rift daemon <socket> [target]");
                    2
                }
            }
        }
        "dev-mcp" => {
            let p = P::parse(rest, &[]);
            let target = p.pos1(0).unwrap_or_else(|| ".".to_string());
            riftd::server::serve_mcp_stdio(&target, g.python_sock.clone())
        }
        other => {
            eprintln!("rift: unknown command '{}'\n\n{}", other, usage());
            2
        }
    }
}

fn main() {
    std::process::exit(real_main());
}
