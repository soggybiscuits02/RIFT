//! Differential driver mirroring `rift check --prove` (cli.cmd_check
//! prove path + _cmd_prove): load-or-report + Tier-0 gate + Tier-2
//! obligations rendered human/agent, --emit-smt script dump.
//!
//! usage: provecheck [--agent] [--emit-smt] [target]

use std::io::Write;

use rift_core::json::Json;
use rift_core::loader::{emit_diags, load_program, LoadError};

fn js(s: &str) -> Json {
    Json::Str(s.to_string())
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// Python `repr` of a counterexample dict ({'x': 5, 'ok': True}).
fn py_dict_repr(v: &Json) -> String {
    match v {
        Json::Object(pairs) => {
            let items: Vec<String> = pairs
                .iter()
                .map(|(k, val)| {
                    let vs = match val {
                        Json::Bool(b) => {
                            if *b {
                                "True".to_string()
                            } else {
                                "False".to_string()
                            }
                        }
                        Json::Int(i) => i.to_string(),
                        Json::Str(s) => rift_core::json::py_str_repr(s),
                        _ => "?".to_string(),
                    };
                    format!("{}: {}", rift_core::json::py_str_repr(k), vs)
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        _ => "{}".to_string(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut agent = false;
    let mut emit_smt = false;
    let mut target: Option<String> = None;
    for a in &args {
        match a.as_str() {
            "--agent" => agent = true,
            "--emit-smt" => emit_smt = true,
            other => target = Some(other.to_string()),
        }
    }
    let target = target.unwrap_or_else(|| ".".to_string());

    // _load_or_report
    let loaded = match load_program(&target) {
        Ok(l) => l,
        Err(LoadError::Failure(f)) => {
            for (file, code, line, col, msg) in &f.rows {
                if agent {
                    let j = obj(vec![
                        ("id", js(code)),
                        ("loc", js(&format!("{}:{}:{}", file, line, col))),
                        ("msg", js(msg)),
                    ]);
                    println!("{}", j.dumps(true));
                } else {
                    eprintln!("{}:{}:{}: {} {}", file, line, col, code, msg);
                }
            }
            std::process::exit(1);
        }
        Err(LoadError::Other(m)) => {
            eprintln!("error: {}", m);
            std::process::exit(1);
        }
    };
    if !loaded.diags.is_empty() {
        for line in emit_diags(&loaded.diags, &loaded.filemap, agent) {
            if agent {
                println!("{}", line);
            } else {
                eprintln!("{}", line);
            }
        }
        std::process::exit(1);
    }

    let prog = &loaded.checker.prog;
    let results = rift_interp::prove::prove_program(prog, true);
    if emit_smt {
        for r in &results {
            println!(";; {} status={}", r.symbol, r.status);
            println!("{}", r.smt);
        }
        return;
    }
    let mut worst = 0i32;
    for r in &results {
        for iss in &r.issues {
            if agent {
                let j = obj(vec![
                    ("id", js(iss.split(':').next().unwrap_or(""))),
                    ("sym", js(&r.symbol)),
                    ("msg", js(iss)),
                ]);
                println!("{}", j.dumps(true));
            } else {
                eprintln!("{}: {}", r.symbol, iss);
            }
            worst = 1;
        }
        for ob in &r.detail {
            if ob.status == "refuted" {
                let line = ob.line;
                let id = if ob.kind == "termination" {
                    "E221"
                } else {
                    "E230"
                };
                let ce_json = ob
                    .counterexample
                    .clone()
                    .unwrap_or_else(|| Json::Object(vec![]));
                let mut pairs: Vec<(&str, Json)> = vec![
                    ("id", js(id)),
                    ("sym", js(&r.symbol)),
                    ("loc", js(&format!("{}:{}", r.symbol, line))),
                    ("msg", js(&ob.msg)),
                    ("counterexample", ce_json.clone()),
                ];
                if let Some(ins) = &ob.fix {
                    pairs.push((
                        "fix",
                        obj(vec![("ins", js(ins))]),
                    ));
                }
                if agent {
                    println!("{}", Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).dumps(true));
                } else {
                    eprintln!(
                        "{}:{}: {} {} counterexample={}",
                        r.symbol,
                        line,
                        id,
                        ob.msg,
                        py_dict_repr(&ce_json)
                    );
                }
                worst = 1;
            } else if ob.status == "unknown" {
                let line = ob.line;
                let msg = format!("smt unknown/timeout: {}", ob.msg);
                if agent {
                    let j = obj(vec![
                        ("id", js("E232")),
                        ("sym", js(&r.symbol)),
                        ("loc", js(&format!("{}:{}", r.symbol, line))),
                        ("msg", js(&msg)),
                    ]);
                    println!("{}", j.dumps(true));
                } else {
                    eprintln!("{}:{}: E232 {}", r.symbol, line, msg);
                }
                worst = 1;
            }
        }
        if agent {
            let j = obj(vec![
                ("symbol", js(&r.symbol)),
                ("status", js(&r.status)),
                ("obligations", Json::Int(r.obligations as i128)),
                ("unsupported", Json::Int(r.unsupported as i128)),
            ]);
            println!("{}", j.dumps(true));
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
    let _ = std::io::stdout().flush();
    std::process::exit(worst);
}
