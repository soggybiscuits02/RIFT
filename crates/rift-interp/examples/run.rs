//! Differential-test driver mirroring the `rift run` / `rift test`
//! / `rift record` / `rift replay` CLI paths of `cli.py`.
//! Usage:
//!   run <target> [--agent] [--sandbox] [--fuel N] [--mem N]
//!                [--seed N] [--allow fs:PATH] [--allow net] [--out FILE]
//!   record <target> [same flags] [--out FILE]
//!   replay <target> --trace FILE [--agent] [--sandbox] ...
//!   test <target> [--agent] [--filter S] [--fuel N] [--iterations N]

use std::process::exit;

use rift_core::json::{dumps_str, Json};
use rift_core::loader::{load_program, LoadError, LoadedProgram};
use rift_interp::machine::Machine;
use rift_interp::runtime::Ctx;
use rift_interp::{find_main, lower_cached, make_ctx, pyjson::py_json_loads};

fn eprint(s: &str) {
    eprintln!("{}", s);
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

struct Opts {
    mode: String,
    target: String,
    agent: bool,
    blame: bool,
    lock_spec: bool,
    sandbox: bool,
    fuel: Option<String>,
    mem: Option<String>,
    seed: Option<String>,
    allow: Vec<String>,
    filter: Option<String>,
    iterations: Option<String>,
    trace: Option<String>,
    out: Option<String>,
}

fn parse_args() -> Opts {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut agent = std::env::var("RIFT_AGENT").map(|v| v == "1").unwrap_or(false);
    let mut o = Opts {
        mode: "run".to_string(),
        target: ".".to_string(),
        agent,
        blame: false,
        lock_spec: false,
        sandbox: false,
        fuel: None,
        mem: None,
        seed: None,
        allow: Vec::new(),
        filter: None,
        iterations: None,
        trace: None,
        out: None,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut val = |i: &mut usize| -> String {
            *i += 1;
            args.get(*i).cloned().unwrap_or_default()
        };
        match a.as_str() {
            "--agent" => o.agent = true,
            "--blame" => o.blame = true,
            "--lock-spec" => o.lock_spec = true,
            "--sandbox" => o.sandbox = true,
            "--fuel" => o.fuel = Some(val(&mut i)),
            "--mem" => o.mem = Some(val(&mut i)),
            "--seed" => o.seed = Some(val(&mut i)),
            "--allow" => o.allow.push(val(&mut i)),
            "--filter" => o.filter = Some(val(&mut i)),
            "--iterations" => o.iterations = Some(val(&mut i)),
            "--trace" => o.trace = Some(val(&mut i)),
            "--out" => o.out = Some(val(&mut i)),
            _ => {
                if let Some(v) = a.strip_prefix("--fuel=") {
                    o.fuel = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--mem=") {
                    o.mem = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--seed=") {
                    o.seed = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--allow=") {
                    o.allow.push(v.to_string());
                } else if let Some(v) = a.strip_prefix("--filter=") {
                    o.filter = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--trace=") {
                    o.trace = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--out=") {
                    o.out = Some(v.to_string());
                } else {
                    positional.push(a.clone());
                }
            }
        }
        i += 1;
    }
    agent = o.agent;
    let _ = agent;
    if !positional.is_empty() {
        o.mode = positional[0].clone();
        if positional.len() > 1 {
            o.target = positional[1].clone();
        }
    }
    if o.mode == "record" {
        o.sandbox = true;
    }
    o
}

fn cwd() -> String {
    std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string())
}

fn load_or_report(target: &str, agent: bool, lock_spec: bool) -> LoadedProgram {
    match load_program(target) {
        Ok(mut l) => {
            if lock_spec {
                let extra = rift_core::loader::spec_lock_diags(
                    &l.checker.prog,
                    &rift_core::loader::target_dir(target),
                );
                if !extra.is_empty() {
                    l.diags.extend(extra);
                    emit_diags(&l, agent);
                    exit(1);
                }
            }
            l
        }
        Err(LoadError::Failure(lf)) => {
            for (f, code, line, col, msg) in &lf.rows {
                if agent {
                    println!(
                        "{{\"id\":{},\"loc\":{},\"msg\":{}}}",
                        dumps_str(code, true),
                        dumps_str(&format!("{}:{}:{}", f, line, col), true),
                        dumps_str(msg, true)
                    );
                } else {
                    eprint(&format!("{}:{}:{}: {} {}", f, line, col, code, msg));
                }
            }
            exit(1);
        }
        Err(e) => {
            eprint(&e.py_str());
            exit(1);
        }
    }
}

fn file_for(loaded: &LoadedProgram, module: &str) -> String {
    loaded
        .filemap
        .iter()
        .find(|(m, _)| m == module)
        .map(|(_, f)| f.clone())
        .unwrap_or_else(|| "main.rf".to_string())
}

fn emit_diags(loaded: &LoadedProgram, agent: bool) {
    for d in &loaded.diags {
        let module = match d.sym.find("::") {
            Some(_) => d.sym.split("::").next().unwrap_or(""),
            None => "",
        };
        let f = file_for(loaded, module);
        if agent {
            println!("{}", d.to_agent(&f));
        } else {
            eprint(&d.human(&f));
        }
    }
}

fn run_args_ctx(o: &Opts, sandbox: bool) -> Ctx {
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
    let seed = o.seed.as_deref().and_then(|s| s.parse::<i128>().ok()).unwrap_or(0);
    let mut ctx = make_ctx(fuel, mem, sandbox, seed, fs_root, allow_net, 0, Vec::new());
    ctx.blame = o.blame;
    ctx
}

fn agent_json_default_seps(pairs: &[(&str, Json)]) -> String {
    // Python json.dumps(obj) default separators (", ", ": ")
    let parts: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}: {}", dumps_str(k, true), v.dumps(true)))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

fn run_main(loaded: &LoadedProgram, ctx: Ctx, o: &Opts, sandbox: bool) -> i32 {
    let root = cwd();
    let _ = sandbox;
    let fns = lower_cached(&loaded.checker, &root);
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let main_sym = find_main(&loaded.checker.prog, prefer.as_deref());
    let main_sym = match main_sym {
        Some(s) => s,
        None => {
            if o.agent {
                println!(
                    "{}",
                    agent_json_default_seps(&[
                        ("id", Json::Str("E000".to_string())),
                        ("msg", Json::Str("no fn main() found in program".to_string())),
                        ("need", Json::Str("fn main()".to_string())),
                    ])
                );
            } else {
                eprint("error: no fn main() found in program");
            }
            return 1;
        }
    };
    let mut machine = Machine::new(Some(&loaded.checker.prog), fns, ctx, true);
    let first_file = loaded.files.first().map(|f| f.display.clone()).unwrap_or_default();
    match machine.call_checked(&main_sym, Vec::new()) {
        Ok(_) => {
            for line in &machine.ctx.out {
                println!("{}", line);
            }
            let trace_mode = machine.ctx.trace_mode;
            if trace_mode == 1 {
                let out_path = o.out.clone().unwrap_or_else(|| "trace.rlog".to_string());
                let mut content = String::new();
                for e in &machine.ctx.trace {
                    content.push_str(&e.dumps(true));
                    content.push('\n');
                }
                let _ = std::fs::write(&out_path, content);
                if o.agent {
                    println!(
                        "{}",
                        agent_json_default_seps(&[
                            ("recorded", Json::Int(machine.ctx.trace.len() as i128)),
                            ("file", Json::Str(out_path.clone())),
                        ])
                    );
                } else {
                    eprint(&format!(
                        "recorded {} capability calls -> {}",
                        machine.ctx.trace.len(),
                        out_path
                    ));
                }
            }
            if trace_mode == 2 {
                if machine.ctx.replay_idx < machine.ctx.replay_log.len() {
                    eprint(&format!(
                        "warning: replay consumed {}/{} entries",
                        machine.ctx.replay_idx,
                        machine.ctx.replay_log.len()
                    ));
                }
            }
            0
        }
        Err(t) => {
            let out: Vec<String> = machine.ctx.out.drain(..).collect();
            for line in &out {
                println!("{}", line);
            }
            if o.agent {
                println!("{}", t.to_agent(&first_file));
            } else {
                let mut s = format!("ERROR {} {}", t.code, t.msg);
                if !t.sym.is_empty() {
                    s.push_str(&format!(" (at {})", t.sym));
                }
                eprint(&s);
                for ln in &machine.ctx.logs {
                    eprint(&format!("  log: {}", ln));
                }
            }
            1
        }
    }
}

fn cmd_replay(loaded: &LoadedProgram, o: &Opts) -> i32 {
    let trace_path = o.trace.clone().unwrap_or_else(|| "trace.rlog".to_string());
    let content = match std::fs::read_to_string(&trace_path) {
        Ok(c) => c,
        Err(_) => {
            eprint(&format!("error: trace file not found: {}", trace_path));
            return 2;
        }
    };
    let mut log: Vec<Json> = Vec::new();
    for ln in content.lines() {
        let t = ln.trim();
        if !t.is_empty() {
            match py_json_loads(t) {
                Ok(v) => log.push(v),
                Err(e) => {
                    eprint(&format!("error: bad trace line: {}", e));
                    return 1;
                }
            }
        }
    }
    let mut ctx = run_args_ctx(o, true);
    ctx.trace_mode = 2;
    let header: Option<Json> = match log.first() {
        Some(first) if first.get("eff").and_then(|v| v.as_str()) == Some("@prog") => {
            Some(first.clone())
        }
        _ => None,
    };
    if let Some(h) = &header {
        if let Some(seed) = h.get("seed").and_then(|v| v.as_int()) {
            ctx.seed = seed; // Python quirk: rng already seeded; field only
        }
    }
    ctx.replay_idx = if header.is_some() { 1 } else { 0 };
    ctx.replay_log = log;
    let fn_name = header
        .as_ref()
        .and_then(|h| h.get("fn"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if let Some(fn_name) = fn_name {
        let root = cwd();
        let fns = lower_cached(&loaded.checker, &root);
        let mut machine = Machine::new(Some(&loaded.checker.prog), fns, ctx, true);
        let first_file = loaded.files.first().map(|f| f.display.clone()).unwrap_or_default();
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
                if o.agent {
                    println!("{}", t.to_agent(&first_file));
                } else {
                    let mut s = format!("ERROR {} {}", t.code, t.msg);
                    if !t.sym.is_empty() {
                        s.push_str(&format!(" (at {})", t.sym));
                    }
                    eprint(&s);
                }
                1
            }
        }
    } else {
        run_main(loaded, ctx, o, true)
    }
}

fn cmd_test(loaded: &mut LoadedProgram, o: &Opts) -> i32 {
    if !loaded.diags.is_empty() {
        emit_diags(loaded, o.agent);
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
        o.filter.as_deref(),
        iterations,
        &workdir,
        o.agent,
        o.blame,
    );
    if o.agent {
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

fn main() {
    let o = parse_args();
    let mode = o.mode.as_str();
    match mode {
        "test" => {
            let mut loaded = load_or_report(&o.target, o.agent, o.lock_spec);
            exit(cmd_test(&mut loaded, &o));
        }
        "replay" => {
            let loaded = load_or_report(&o.target, o.agent, o.lock_spec);
            if !loaded.diags.is_empty() {
                emit_diags(&loaded, o.agent);
                exit(1);
            }
            exit(cmd_replay(&loaded, &o));
        }
        "record" => {
            let loaded = load_or_report(&o.target, o.agent, o.lock_spec);
            if !loaded.diags.is_empty() {
                emit_diags(&loaded, o.agent);
                exit(1);
            }
            let mut ctx = run_args_ctx(&o, true);
            ctx.trace_mode = 1;
            ctx.trace.clear();
            exit(run_main(&loaded, ctx, &o, true));
        }
        _ => {
            // run (and sandbox via --sandbox)
            let loaded = load_or_report(&o.target, o.agent, o.lock_spec);
            if !loaded.diags.is_empty() {
                emit_diags(&loaded, o.agent);
                exit(1);
            }
            let ctx = run_args_ctx(&o, o.sandbox);
            exit(run_main(&loaded, ctx, &o, o.sandbox));
        }
    }
}
