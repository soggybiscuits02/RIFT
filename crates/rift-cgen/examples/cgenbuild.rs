//! Differential driver mirroring `cli.cmd_build` (native + wasm
//! paths, human/agent rendering): load + check-gate + lower_cached
//! + Tier-2 proven/total (rift-interp::prove) + generate_c +
//! compile_c. Only the zipapp/--lib packaging paths stay
//! Python-side; generated C is byte-identical either way.
//!
//! usage: cgenbuild [--agent] [--threaded] [--release] [--wasm]
//!                    [--link-obj OBJ]... [--link LIB]...
//!                    [-o OUT] [target]

use std::collections::HashSet;
use std::io::Write;

use rift_core::json::Json;
use rift_core::loader::{emit_diags, load_program, LoadError};
use rift_core::types::Prog;

/// Windows toolchains append `.exe` to extensionless `-o` names;
/// name the output explicitly (mirrors rift-cli's exe_path).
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

fn find_main(prog: &Prog, prefer_module: Option<&str>) -> Option<String> {
    let mut cands: Vec<String> = prog
        .fns
        .iter()
        .filter(|(q, s)| q.ends_with("::main") && s.decl.is_some())
        .map(|(q, _)| q.clone())
        .collect();
    if cands.is_empty() {
        return None;
    }
    if let Some(pref) = prefer_module {
        for q in &cands {
            if q.split("::").next() == Some(pref) {
                return Some(q.clone());
            }
        }
    }
    cands.sort();
    Some(cands.remove(0))
}

fn e300(agent: bool, msg: &str) {
    if agent {
        let line = Json::Object(vec![
            ("id".to_string(), Json::Str("E300".to_string())),
            ("msg".to_string(), Json::Str(msg.to_string())),
        ])
        .dumps(true);
        println!("{}", line);
    } else {
        eprintln!("error: {}", msg);
    }
}

fn e095(agent: bool, msg: &str) {
    if agent {
        let line = Json::Object(vec![
            ("id".to_string(), Json::Str("E095".to_string())),
            ("msg".to_string(), Json::Str(msg.to_string())),
        ])
        .dumps(true);
        println!("{}", line);
    } else {
        eprintln!("error: E095: {}", msg);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut agent = false;
    let mut threaded = false;
    let mut release = false;
    let mut wasm = false;
    let mut zipapp = false;
    let mut link_obj: Vec<String> = Vec::new();
    let mut link: Vec<String> = Vec::new();
    let mut out: Option<String> = None;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--agent" => agent = true,
            "--threaded" => threaded = true,
            "--release" => release = true,
            "--wasm" => wasm = true,
            "--zipapp" | "--lib" => zipapp = true,
            "--link-obj" => {
                i += 1;
                if i < args.len() {
                    link_obj.push(args[i].clone());
                }
            }
            "--link" => {
                i += 1;
                if i < args.len() {
                    link.push(args[i].clone());
                }
            }
            "-o" | "--out" => {
                i += 1;
                if i < args.len() {
                    out = Some(args[i].clone());
                }
            }
            a if a.starts_with("-o") && a.len() > 2 => out = Some(a[2..].to_string()),
            a => target = Some(a.to_string()),
        }
        i += 1;
    }
    let target = target.unwrap_or_else(|| ".".to_string());

    // _link_args
    let mut link_args: Vec<String> = link_obj.clone();
    for lib in &link {
        if lib.starts_with('-')
            || lib.starts_with('/')
            || lib.ends_with(".so")
            || lib.ends_with(".a")
            || lib.ends_with(".o")
            || lib.contains('/')
        {
            link_args.push(lib.clone());
        } else {
            link_args.push(format!("-l{}", lib));
        }
    }

    let loaded = match load_program(&target) {
        Ok(l) => l,
        Err(LoadError::Failure(f)) => {
            for (file, code, line, col, msg) in &f.rows {
                if agent {
                    let j = Json::Object(vec![
                        ("id".to_string(), Json::Str(code.clone())),
                        (
                            "loc".to_string(),
                            Json::Str(format!("{}:{}:{}", file, line, col)),
                        ),
                        ("msg".to_string(), Json::Str(msg.clone())),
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
    if zipapp {
        // cli.cmd_build's zipapp path packages the Python sources
        // (zlib-deflated zip archive) — Python-implementation
        // packaging, outside the Rust emitter surface.
        eprintln!("error: --zipapp/--lib packaging is not supported by the Rust build driver");
        std::process::exit(2);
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
    let out = out.unwrap_or(stem);

    if wasm && threaded {
        e095(agent, "threaded par not supported on wasm32-wasi");
        std::process::exit(1);
    }
    if wasm && !link_args.is_empty() {
        e095(agent, "--link-obj/--link are native-only (not supported for --wasm)");
        std::process::exit(1);
    }

    let fns = rift_interp::lower_cached(&loaded.checker, &loaded.root);
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let entry = match find_main(&loaded.checker.prog, prefer.as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("error: no fn main() found (native/wasm builds need an entry point)");
            std::process::exit(1);
        }
    };

    // cli.cmd_build Tier-2 block: @total/@verify-marked fns run the
    // prover; proved fns elide checks in release codegen, proved
    // @total fns get tail-call treatment, and a refuted/failed
    // @total is a hard E221 build error.
    let prog = &loaded.checker.prog;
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
                if agent {
                    let j = Json::Object(vec![
                        ("id".to_string(), Json::Str("E221".to_string())),
                        ("sym".to_string(), Json::Str(r.symbol.clone())),
                        ("msg".to_string(), Json::Str(msg)),
                    ]);
                    println!("{}", j.dumps(true));
                } else {
                    eprintln!("error: E221 {}", msg);
                }
                std::process::exit(1);
            }
        }
        if proven.is_empty() && total_fns.is_empty() && release {
            eprintln!("note: --release: no Tier-2 proofs available; metering elided, arithmetic checks kept");
        }
    }
    let csrc = match rift_cgen::generate_c(
        &loaded.checker.prog,
        &fns,
        &entry,
        threaded,
        release,
        &proven,
        &total_fns,
    ) {
        Ok(s) => s,
        Err(e) => {
            e300(agent, &e.0);
            std::process::exit(1);
        }
    };
    if wasm {
        let wasm_out = if out.ends_with(".wasm") {
            out.clone()
        } else {
            format!("{}.wasm", out)
        };
        match rift_cgen::compile_c(&csrc, &wasm_out, "wasi", &[], false, release) {
            Ok(_) => {}
            Err(e) => {
                e300(agent, &e.0);
                std::process::exit(1);
            }
        }
        let mut syms: Vec<&String> = fns.iter().map(|(k, _)| k).collect();
        syms.sort();
        let manifest = Json::Object(vec![
            ("component".to_string(), Json::Str("rift/v0.1".to_string())),
            ("target".to_string(), Json::Str("wasm32-wasi".to_string())),
            ("entry".to_string(), Json::Str(entry.clone())),
            (
                "symbols".to_string(),
                Json::Array(syms.iter().map(|s| Json::Str(s.to_string())).collect()),
            ),
        ]);
        let _ = std::fs::write(
            format!("{}.json", wasm_out),
            manifest.dumps(true),
        );
        println!("built {} (WASI module, entry {})", wasm_out, entry);
        return;
    }
    let exe_out = exe_path(&out);
    match rift_cgen::compile_c(&csrc, &exe_out, "native", &link_args, threaded, release) {
        Ok(_) => {}
        Err(e) => {
            e300(agent, &e.0);
            std::process::exit(1);
        }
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
}
