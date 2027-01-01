//! RIFT interpreter — Rust transcription of `src/rift/interp.py`,
//! `runtime.py`, `contracts.py` and `fuzz.py` (docs/rust-port.md M4b).
//!
//! Executes lowered RIR under a deterministic Ctx: coalesced fuel
//! ticks (E901), memory accounting (E902), capability dispatch
//! through the Ctx vtable (mocks, sandbox denial, record/replay),
//! and a cooperative `par` scheduler mirroring the Python
//! generator-based engine frame for frame.

pub mod contracts;
pub mod db;
pub mod equiv;
pub mod fuzz;
pub mod machine;
pub mod mutate;
pub mod prove;
pub mod pyjson;
pub mod regex_engine;
pub mod rng;
pub mod runtime;
pub mod smt;
pub mod testrun;
pub mod trap;
pub mod val;

pub use machine::{Machine, SchedRecord};
pub use runtime::Ctx;
pub use trap::RiftTrap;
pub use val::Value;

use std::collections::HashMap;
use std::rc::Rc;

use rift_core::ast::Item;
use rift_core::hash::content_hash;
use rift_core::json::Json;
use rift_core::store::{cache_get, cache_put};
use rift_core::types::{Checker, Prog};
use rift_rir::{RirBlock, RirFn};

pub const CACHE_VERSION: &str = "rir-v12";

/// `cli.lower_cached`: bundle-cache keyed lowering. Returns the
/// ordered (symbol, RirFn) list exactly as `lower_program`
/// produces, reading/writing the same `.rift/cache` files as the
/// Python oracle (bundle + per-item markers).
pub fn lower_cached(
    checker: &Checker,
    root: &str,
) -> Vec<(String, RirFn)> {
    let prog = &checker.prog;
    let mut keys: Vec<String> = Vec::new();
    let mut mods: Vec<&(String, rift_core::ast::FileAst)> = prog.modules.iter().collect();
    mods.sort_by(|a, b| a.0.cmp(&b.0));
    for (mod_name, file) in mods {
        for item in &file.items {
            if let Item::Fn(decl) = item {
                keys.push(format!(
                    "{}::{}={}",
                    mod_name,
                    decl.name,
                    content_hash(&rift_core::fmt::format_item(item))
                ));
            }
        }
    }
    let mut sorted_keys = keys.clone();
    sorted_keys.sort();
    let bundle_key = content_hash(&format!("{}|{}", CACHE_VERSION, sorted_keys.join("|")));
    if let Some(cached) = cache_get(root, &format!("bundle_{}", bundle_key)) {
        if let Some(fns_json) = cached.get("fns") {
            if let Some(fns) = fns_from_json(fns_json) {
                for k in &keys {
                    cache_put(
                        root,
                        &format!("item_{}", content_hash(&format!("{}|{}", CACHE_VERSION, k))),
                        &Json::Object(vec![("key".to_string(), Json::Str(k.clone()))]),
                    );
                }
                return fns;
            }
        }
    }
    let fns = rift_rir::lower_program(prog, checker);
    let bundle = Json::Object(vec![(
        "fns".to_string(),
        Json::Object(fns.iter().map(|(k, v)| (k.clone(), v.to_json())).collect()),
    )]);
    cache_put(root, &format!("bundle_{}", bundle_key), &bundle);
    for k in &keys {
        cache_put(
            root,
            &format!("item_{}", content_hash(&format!("{}|{}", CACHE_VERSION, k))),
            &Json::Object(vec![("key".to_string(), Json::Str(k.clone()))]),
        );
    }
    fns
}

fn fns_from_json(j: &Json) -> Option<Vec<(String, RirFn)>> {
    let pairs = match j {
        Json::Object(p) => p,
        _ => return None,
    };
    let mut out = Vec::new();
    for (sym, fj) in pairs {
        out.push((sym.clone(), rir_from_json(fj)?));
    }
    Some(out)
}

fn rir_from_json(j: &Json) -> Option<RirFn> {
    let get_strs = |key: &str| -> Vec<String> {
        match j.get(key) {
            Some(Json::Array(a)) => a
                .iter()
                .filter_map(|v| match v {
                    Json::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    };
    let get_str_map = |key: &str| -> Vec<(String, String)> {
        match j.get(key) {
            Some(Json::Object(p)) => p
                .iter()
                .filter_map(|(k, v)| match v {
                    Json::Str(s) => Some((k.clone(), s.clone())),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut blocks: Vec<(i64, RirBlock)> = Vec::new();
    if let Some(Json::Object(bp)) = j.get("blocks") {
        for (bid_s, bj) in bp {
            let bid: i64 = bid_s.parse().ok()?;
            let insts = match bj.get("insts") {
                Some(Json::Array(a)) => a.clone(),
                _ => Vec::new(),
            };
            let term = bj.get("term").cloned().unwrap_or(Json::Null);
            blocks.push((bid, RirBlock { insts, term }));
        }
    }
    let val_sizes: Vec<(String, i64)> = match j.get("val_sizes") {
        Some(Json::Object(p)) => p
            .iter()
            .filter_map(|(k, v)| match v {
                Json::Int(i) => Some((k.clone(), *i as i64)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(RirFn {
        symbol: match j.get("symbol") {
            Some(Json::Str(s)) => s.clone(),
            _ => return None,
        },
        params: get_strs("params"),
        param_slots: get_strs("param_slots"),
        slots: get_strs("slots"),
        slot_modes: get_str_map("slot_modes"),
        val_sizes,
        val_modes: get_str_map("val_modes"),
        blocks,
        entry: match j.get("entry") {
            Some(Json::Int(i)) => *i as i64,
            _ => 0,
        },
        extern_sym: match j.get("extern") {
            Some(Json::Str(s)) => Some(s.clone()),
            _ => None,
        },
        next_val: 0,
        next_block: 0,
    })
}

/// `cli.find_main`.
pub fn find_main(prog: &Prog, prefer_module: Option<&str>) -> Option<String> {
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

/// `cli.make_ctx` defaults.
pub fn make_ctx(
    fuel: Option<i128>,
    mem: Option<i128>,
    sandbox: bool,
    seed: i128,
    fs_root: Option<String>,
    allow_net: bool,
    trace_mode: i128,
    replay_log: Vec<Json>,
) -> Ctx {
    let fuel = if sandbox && fuel.is_none() {
        Some(10_000_000)
    } else {
        fuel
    };
    let mem = if sandbox && mem.is_none() {
        Some(512 * 1024 * 1024)
    } else {
        mem
    };
    let mut ctx = Ctx::new();
    ctx.fuel = fuel;
    ctx.mem_limit = mem;
    ctx.seed = seed;
    ctx.rng = rng::PyRandom::new(seed);
    ctx.deterministic = sandbox;
    ctx.fs_root = fs_root;
    ctx.net_allowed = if sandbox { allow_net } else { true };
    ctx.trace_mode = trace_mode;
    ctx.replay_log = replay_log;
    ctx
}

/// Convenience: build a Machine over lowered fns.
pub fn machine<'a>(
    prog: Option<&'a Prog>,
    fns: Vec<(String, RirFn)>,
    ctx: Ctx,
    enforce: bool,
) -> Machine<'a> {
    Machine::new(prog, fns, ctx, enforce)
}

pub fn fns_map(fns: Vec<(String, RirFn)>) -> HashMap<String, Rc<RirFn>> {
    fns.into_iter().map(|(k, v)| (k, Rc::new(v))).collect()
}
