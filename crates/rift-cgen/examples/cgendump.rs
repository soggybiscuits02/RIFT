//! Differential driver mirroring `cli.cmd_build`'s generation step:
//! load + check + lower + `generate_c`, C source to stdout.
//! On CodegenError: `error: {msg}` to stderr, exit 1 (the human-mode
//! cli.py rendering). Load failures / diags exit 2 (probe skips).
//!
//! usage: cgendump [--threaded] [--release]
//!                  [--proven q1,q2] [--total q1,q2] <target>

use std::collections::HashSet;
use std::io::Write;

use rift_core::loader::{load_program, LoadError};
use rift_core::types::Prog;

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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut threaded = false;
    let mut release = false;
    let mut proven: HashSet<String> = HashSet::new();
    let mut total: HashSet<String> = HashSet::new();
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--threaded" => threaded = true,
            "--release" => release = true,
            "--proven" => {
                i += 1;
                if i < args.len() {
                    for q in args[i].split(',') {
                        if !q.is_empty() {
                            proven.insert(q.to_string());
                        }
                    }
                }
            }
            "--total" => {
                i += 1;
                if i < args.len() {
                    for q in args[i].split(',') {
                        if !q.is_empty() {
                            total.insert(q.to_string());
                        }
                    }
                }
            }
            a => target = Some(a.to_string()),
        }
        i += 1;
    }
    let target = target.unwrap_or_else(|| ".".to_string());
    let loaded = match load_program(&target) {
        Ok(l) => l,
        Err(LoadError::Failure(f)) => {
            eprintln!("load failure: {}", f.py_str());
            std::process::exit(2);
        }
        Err(LoadError::Other(m)) => {
            eprintln!("load error: {}", m);
            std::process::exit(2);
        }
    };
    if !loaded.diags.is_empty() {
        eprintln!("diags: {}", loaded.diags.len());
        std::process::exit(2);
    }
    let prefer = loaded.files.first().map(|f| f.module.clone());
    let entry = match find_main(&loaded.checker.prog, prefer.as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("error: no fn main() found (native/wasm builds need an entry point)");
            std::process::exit(2);
        }
    };
    let fns = rift_rir::lower_program(&loaded.checker.prog, &loaded.checker);
    match rift_cgen::generate_c(
        &loaded.checker.prog,
        &fns,
        &entry,
        threaded,
        release,
        &proven,
        &total,
    ) {
        Ok(src) => {
            let mut so = std::io::stdout().lock();
            let _ = so.write_all(src.as_bytes());
            let _ = so.flush();
        }
        Err(e) => {
            eprintln!("error: {}", e.0);
            std::process::exit(1);
        }
    }
}
