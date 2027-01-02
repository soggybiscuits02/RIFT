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
use rift_core::store::{cache_dir_for, cache_put};
use rift_core::types::{Checker, Prog};
use rift_rir::{RirBlock, RirFn};

pub const CACHE_VERSION: &str = "rir-v13";

pub use cache::fn_cache_keys;

/// `cli.lower_cached`: per-symbol-cache keyed lowering (Bet 1).
/// Returns the ordered (symbol, RirFn) list exactly as
/// `lower_program` produces, reading/writing the same
/// `.rift/cache` files as the Python oracle: one entry per
/// top-level fn (owner + its synthetics) in 256 sharded files
/// `shard_<hh>.json` (hh = key prefix), keyed by the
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
    // Phase timing (printed when RIFT_TIMING is set; bench incr
    // lane). Accumulators are always maintained (sub-ms overhead)
    // so timed runs measure the real pipeline.
    let timing = std::env::var_os("RIFT_TIMING").is_some();
    let t_all = std::time::Instant::now();
    let mut hit_read_ms = 0.0f64;
    let mut hit_parse_ms = 0.0f64;
    let mut recon_ms = 0.0f64;
    let mut miss_lower_ms = 0.0f64;
    let mut entry_write_ms = 0.0f64;
    let plan = cache::build_plan(checker);
    let plan_ms = t_all.elapsed().as_secs_f64() * 1000.0;
    if plan.dirty {
        return rift_rir::lower_program(&checker.prog, checker);
    }
    let mut out: Vec<(String, RirFn)> = Vec::new();
    let mut lw = rift_rir::Lowerer::new(&checker.prog, checker);
    let cache_dir = cache_dir_for(root);
    // Sharded entry store: 256 files `shard_<hh>.json` (hh = first
    // two hex chars of the entry key), each a JSON object mapping
    // entry key -> payload. Shards load lazily on first need and
    // flush once per dirty shard at the end, so a warm run reads
    // fast and an edit run writes one shard plus any new markers.
    // (Measured on the incr lane: at 6001 fns, JSON parse of all
    // entries cost ~35 ms while rewriting 6001 marker files cost
    // 274-1153 ms — hence write-if-missing markers below.)
    let mut shards: HashMap<String, Vec<(String, Json)>> = HashMap::new();
    let mut dirty_shards: std::collections::HashSet<String> = Default::default();
    for d in &plan.decls {
        let hh = d.key[..2].to_string();
        let entries = shards.entry(hh.clone()).or_insert_with(|| {
            let p = std::path::Path::new(&cache_dir).join(format!("shard_{}.json", hh));
            let t_r = std::time::Instant::now();
            let text = std::fs::read_to_string(&p).ok();
            hit_read_ms += t_r.elapsed().as_secs_f64() * 1000.0;
            match text.and_then(|t| {
                let t_p = std::time::Instant::now();
                let j = Json::parse(&t).ok();
                hit_parse_ms += t_p.elapsed().as_secs_f64() * 1000.0;
                j
            }) {
                Some(Json::Object(pairs)) => pairs,
                _ => Vec::new(),
            }
        });
        let hit = entries.iter().find(|(k, _)| k == &d.key).map(|(_, v)| v.clone());
        if let Some(entry) = hit {
            if entry.get("key") == Some(&Json::Str(d.key.clone())) {
                if let Some(fns_json) = entry.get("fns") {
                    let t_c = std::time::Instant::now();
                    let parsed = fns_from_json(fns_json);
                    recon_ms += t_c.elapsed().as_secs_f64() * 1000.0;
                    if let Some(fns) = parsed {
                        if group_ok(&fns, &d.sym) {
                            out.extend(fns);
                            continue;
                        }
                    }
                }
            }
        }
        let t_m = std::time::Instant::now();
        lw.lower_decl(&d.mod_name, &d.decl);
        let mut group = std::mem::take(&mut lw.fns);
        for (_, f) in group.iter_mut() {
            rift_rir::run_perceus_pass(f);
            rift_rir::run_fuel_pass(f);
        }
        miss_lower_ms += t_m.elapsed().as_secs_f64() * 1000.0;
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
        // Replace any stale same-key payload, else append.
        match entries.iter_mut().find(|(k, _)| k == &d.key) {
            Some(slot) => slot.1 = payload,
            None => entries.push((d.key.clone(), payload)),
        }
        dirty_shards.insert(hh);
        out.extend(group);
    }
    let t_w = std::time::Instant::now();
    for hh in &dirty_shards {
        cache_put(
            root,
            &format!("shard_{}", hh),
            &Json::Object(shards[hh].clone()),
        );
    }
    entry_write_ms = t_w.elapsed().as_secs_f64() * 1000.0;
    // Markers for `check` stats: filename is content-derived, so
    // write only when missing (rewriting 6001 markers per run
    // measured slower than all other phases combined).
    let t_mk = std::time::Instant::now();
    for d in &plan.decls {
        let marker = format!(
            "item_{}",
            content_hash(&format!("{}|{}", CACHE_VERSION, d.item_key))
        );
        let marker_path = std::path::Path::new(&cache_dir).join(format!("{}.json", marker));
        if !marker_path.exists() {
            cache_put(
                root,
                &marker,
                &Json::Object(vec![("key".to_string(), Json::Str(d.item_key.clone()))]),
            );
        }
    }
    let marker_write_ms = t_mk.elapsed().as_secs_f64() * 1000.0;
    if timing {
        eprintln!(
            "RIFTTIMING plan_ms={:.1} hit_read_ms={:.1} hit_parse_ms={:.1} recon_ms={:.1} miss_lower_ms={:.1} entry_write_ms={:.1} marker_write_ms={:.1} dirty_shards={} lower_total_ms={:.1}",
            plan_ms,
            hit_read_ms,
            hit_parse_ms,
            recon_ms,
            miss_lower_ms,
            entry_write_ms,
            marker_write_ms,
            dirty_shards.len(),
            t_all.elapsed().as_secs_f64() * 1000.0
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
