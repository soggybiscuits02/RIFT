//! RIFT interpreter — Rust transcription of `src/rift/interp.py`,
//! `runtime.py`, `contracts.py` and `fuzz.py` (docs/rust-port.md M4b).
//!
//! Executes lowered RIR under a deterministic Ctx: coalesced fuel
//! ticks (E901), memory accounting (E902), capability dispatch
//! through the Ctx vtable (mocks, sandbox denial, record/replay),
//! and a cooperative `par` scheduler mirroring the Python
//! generator-based engine frame for frame.

pub mod cache;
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

use rift_core::hash::content_hash;
use rift_core::json::Json;
use rift_core::store::{cache_get, cache_put};
use rift_core::types::{Checker, Prog};
use rift_rir::{RirBlock, RirFn};

pub const CACHE_VERSION: &str = "rir-v13";

pub use cache::fn_cache_keys;

/// `cli.lower_cached`: per-symbol-cache keyed lowering (Bet 1).
/// Returns the ordered (symbol, RirFn) list exactly as
/// `lower_program` produces, reading/writing the same
/// `.rift/cache` files as the Python oracle: one `fn_<key>.json`
/// entry per top-level fn (owner + its synthetics), keyed by the
/// fn's own text plus the interface hashes of everything it
/// references (see `cache.rs`), plus legacy per-item markers for
/// `check` cache stats. Misses lower through one shared
/// `Lowerer` in declaration order, so a fully cold run is
/// identical to `lower_program`; synthetic names are
/// owner-prefixed, so per-entry counter resets stay consistent.
/// Hit entries keep the spans of the run that stored them (as
/// comment-only edits already did under the bundle cache).
pub fn lower_cached(
    checker: &Checker,
    root: &str,
) -> Vec<(String, RirFn)> {
    let plan = cache::build_plan(checker);
    if plan.dirty {
        return rift_rir::lower_program(&checker.prog, checker);
    }
    let mut out: Vec<(String, RirFn)> = Vec::new();
    let mut lw = rift_rir::Lowerer::new(&checker.prog, checker);
    for d in &plan.decls {
        if let Some(entry) = cache_get(root, &format!("fn_{}", d.key)) {
            if entry.get("key") == Some(&Json::Str(d.key.clone())) {
                if let Some(fns) = entry.get("fns").and_then(fns_from_json) {
                    if group_ok(&fns, &d.sym) {
                        out.extend(fns);
                        continue;
                    }
                }
            }
        }
        lw.lower_decl(&d.mod_name, &d.decl);
        let mut group = std::mem::take(&mut lw.fns);
        for (_, f) in group.iter_mut() {
            rift_rir::run_perceus_pass(f);
            rift_rir::run_fuel_pass(f);
        }
        let payload = Json::Object(vec![
            ("key".to_string(), Json::Str(d.key.clone())),
            (
                "fns".to_string(),
                Json::Object(
                    group
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_json()))
                        .collect(),
                ),
            ),
        ]);
        cache_put(root, &format!("fn_{}", d.key), &payload);
        out.extend(group);
    }
    for d in &plan.decls {
        cache_put(
            root,
            &format!(
                "item_{}",
                content_hash(&format!("{}|{}", CACHE_VERSION, d.item_key))
            ),
            &Json::Object(vec![("key".to_string(), Json::Str(d.item_key.clone()))]),
        );
    }
    out
}

/// A cached group belongs to `owner` iff it contains the owner
/// and only owner-prefixed synthetics (`::__lambda_N`,
/// `::__contract_N`, `__poll` and their nested synthetics).
fn group_ok(fns: &[(String, RirFn)], owner: &str) -> bool {
    !fns.is_empty()
        && fns.iter().any(|(s, _)| s == owner)
        && fns.iter().all(|(s, _)| {
            s == owner
                || s.strip_prefix(owner)
                    .map(|rest| rest.starts_with("::") || rest.starts_with("__poll"))
                    .unwrap_or(false)
        })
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
