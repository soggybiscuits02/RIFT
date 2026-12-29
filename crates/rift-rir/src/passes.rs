//! Perceus + Fuel passes — transcription of the pass section of
//! `src/rift/rir.py`.
//!
//! 1. Perceus — Dup only when an ARC value is consumed and still
//!    live; Drop after last use; dead ARC alloc + fresh alloc fuse
//!    into ReuseAlloc. `own`/`~T` values emit zero Dup/Drop.
//! 2. Fuel — one coalesced FuelTick at entry and loop headers.

use crate::{inst, jobj, jint, jstr, RirFn};
use rift_core::json::Json;
use std::collections::{HashMap, HashSet};

fn get<'a>(inst: &'a Json, key: &str) -> Option<&'a Json> {
    match inst {
        Json::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn op_of(inst: &Json) -> String {
    match get(inst, "op") {
        Some(Json::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

fn i64_of(v: Option<&Json>) -> Option<i64> {
    match v {
        Some(Json::Int(i)) => Some(*i as i64),
        _ => None,
    }
}

fn dst_of(inst: &Json) -> Option<i64> {
    i64_of(get(inst, "dst"))
}

/// Python `d(...)`: drop Nones.
fn d1(x: Option<i64>) -> Vec<i64> {
    match x {
        Some(v) => vec![v],
        None => Vec::new(),
    }
}

fn d2(a: Option<i64>, b: Option<i64>) -> Vec<i64> {
    let mut out = d1(a);
    out.extend(d1(b));
    out
}

fn list_i64(inst: &Json, key: &str) -> Vec<i64> {
    match get(inst, key) {
        Some(Json::Array(xs)) => xs.iter().filter_map(|x| i64_of(Some(x))).collect(),
        _ => Vec::new(),
    }
}

fn field_of(inst: &Json, key: &str) -> Option<i64> {
    i64_of(get(inst, key))
}

/// (defs, uses, escaping_uses, consuming_uses) as ValId lists.
fn defs_uses(inst: &Json) -> (Vec<i64>, Vec<i64>, Vec<i64>, Vec<i64>) {
    let op = op_of(inst);
    match op.as_str() {
        "const" | "load" | "alloc" | "closure" | "range" | "len" => {
            if op == "closure" {
                let uses: Vec<i64> = match get(inst, "captures") {
                    Some(Json::Object(pairs)) => pairs
                        .iter()
                        .filter_map(|(_, v)| i64_of(Some(v)))
                        .collect(),
                    _ => Vec::new(),
                };
                return (d1(dst_of(inst)), uses.clone(), uses, Vec::new());
            }
            (d1(dst_of(inst)), Vec::new(), Vec::new(), Vec::new())
        }
        "listlit" => {
            let uses = list_i64(inst, "elems");
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "dictlit" => {
            let mut uses = Vec::new();
            if let Some(Json::Array(pairs)) = get(inst, "pairs") {
                for pair in pairs {
                    if let Json::Array(xs) = pair {
                        for x in xs {
                            if let Some(v) = i64_of(Some(x)) {
                                uses.push(v);
                            }
                        }
                    }
                }
            }
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "structlit" => {
            let mut uses = Vec::new();
            if let Some(Json::Array(fields)) = get(inst, "fields") {
                for f in fields {
                    if let Json::Array(xs) = f {
                        if xs.len() >= 2 {
                            if let Some(v) = i64_of(Some(&xs[1])) {
                                uses.push(v);
                            }
                        }
                    }
                }
            }
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "binop" => (
            d1(dst_of(inst)),
            d2(field_of(inst, "a"), field_of(inst, "b")),
            Vec::new(),
            Vec::new(),
        ),
        "unop" => (
            d1(dst_of(inst)),
            d1(field_of(inst, "a")),
            Vec::new(),
            Vec::new(),
        ),
        "indexget" => (
            d1(dst_of(inst)),
            d2(field_of(inst, "arr"), field_of(inst, "idx")),
            Vec::new(),
            d1(field_of(inst, "arr")),
        ),
        "fieldget" => (
            d1(dst_of(inst)),
            d1(field_of(inst, "obj")),
            Vec::new(),
            d1(field_of(inst, "obj")),
        ),
        "store" => {
            let uses = d1(field_of(inst, "src"));
            (Vec::new(), uses.clone(), uses, Vec::new())
        }
        "fieldset" => {
            let uses = d2(field_of(inst, "obj"), field_of(inst, "val"));
            (
                Vec::new(),
                uses,
                d1(field_of(inst, "val")),
                d1(field_of(inst, "obj")),
            )
        }
        "indexset" => {
            let mut uses = d1(field_of(inst, "arr"));
            uses.extend(d1(field_of(inst, "idx")));
            uses.extend(d1(field_of(inst, "val")));
            (
                Vec::new(),
                uses,
                d1(field_of(inst, "val")),
                d1(field_of(inst, "arr")),
            )
        }
        "call" => {
            let uses = list_i64(inst, "args");
            (d1(dst_of(inst)), uses.clone(), uses.clone(), uses)
        }
        "callval" => {
            let mut uses = d1(field_of(inst, "fn"));
            uses.extend(list_i64(inst, "args"));
            (d1(dst_of(inst)), uses.clone(), uses.clone(), uses)
        }
        "method" => {
            let mut uses = d1(field_of(inst, "obj"));
            uses.extend(list_i64(inst, "args"));
            (d1(dst_of(inst)), uses.clone(), uses.clone(), uses)
        }
        "tasknew" => {
            let uses = list_i64(inst, "args");
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "taskpoll" => (
            d2(dst_of(inst), field_of(inst, "ready")),
            d1(field_of(inst, "obj")),
            d1(field_of(inst, "obj")),
            Vec::new(),
        ),
        "taskcheck" => {
            let uses = d2(field_of(inst, "obj"), field_of(inst, "task"));
            (
                d2(dst_of(inst), field_of(inst, "ready")),
                uses.clone(),
                uses,
                Vec::new(),
            )
        }
        "taskawait" => {
            let uses = d1(field_of(inst, "obj"));
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "taskdone" => {
            let uses = d2(field_of(inst, "obj"), field_of(inst, "src"));
            (Vec::new(), uses.clone(), uses, Vec::new())
        }
        "taskget" => {
            let uses = d1(field_of(inst, "obj"));
            (d1(dst_of(inst)), uses.clone(), uses, Vec::new())
        }
        "taskset" => {
            let uses = d2(field_of(inst, "obj"), field_of(inst, "src"));
            (Vec::new(), uses.clone(), uses, Vec::new())
        }
        "contractcheck" => (Vec::new(), d1(field_of(inst, "val")), Vec::new(), Vec::new()),
        "snapcopy" => {
            let uses = d1(field_of(inst, "src"));
            (d1(dst_of(inst)), uses, d1(dst_of(inst)), Vec::new())
        }
        "optprop" | "forceunwrap" => {
            (d1(dst_of(inst)), d1(field_of(inst, "src")), Vec::new(), Vec::new())
        }
        "assert" => (Vec::new(), d1(field_of(inst, "cond")), Vec::new(), Vec::new()),
        "mockbegin" => {
            let uses = d1(field_of(inst, "src"));
            (Vec::new(), uses.clone(), uses, Vec::new())
        }
        "refine" | "fueltick" | "mockend" | "dup" | "drop" => {
            (Vec::new(), d1(field_of(inst, "src")), Vec::new(), Vec::new())
        }
        "reusealloc" => (
            d1(dst_of(inst)),
            d1(field_of(inst, "dead")),
            Vec::new(),
            Vec::new(),
        ),
        _ => (d1(dst_of(inst)), Vec::new(), Vec::new(), Vec::new()),
    }
}

fn term_kind(term: &Json) -> String {
    match get(term, "kind") {
        Some(Json::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

pub fn run_perceus_pass(fn_: &mut RirFn) {
    let modes: HashMap<i64, String> = fn_
        .val_modes
        .iter()
        .map(|(k, v)| (k.parse::<i64>().unwrap_or(-1), v.clone()))
        .collect();
    let sizes: HashMap<i64, i64> = fn_
        .val_sizes
        .iter()
        .map(|(k, v)| (k.parse::<i64>().unwrap_or(-1), *v))
        .collect();
    // Python: modes.get(u, "arc") == "arc" — only exact "arc" (or
    // missing) qualifies; "own"/"~" do not.
    let arc = |u: i64| modes.get(&u).map(|m| m.as_str()).unwrap_or("arc") == "arc";

    for (_, blk) in fn_.blocks.iter_mut() {
        let term = blk.term.clone();
        let mut live: HashSet<i64> = HashSet::new();
        if term_kind(&term) == "ret" {
            if let Some(v) = i64_of(get(&term, "val")) {
                live.insert(v);
            }
        }
        if term_kind(&term) == "branch" {
            if let Some(v) = i64_of(get(&term, "cond")) {
                live.insert(v);
            }
        }
        let mut escaped: HashSet<i64> = HashSet::new();
        let mut dead_by_size: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut out_rev: Vec<Json> = Vec::new();
        let insts = blk.insts.clone();
        for ij in insts.iter().rev() {
            let (defs, uses, esc, consuming) = defs_uses(ij);
            let op = op_of(ij);
            // fuse Drop+Alloc into ReuseAlloc (forward: alloc reuses dead)
            if op == "alloc" {
                let dst = dst_of(ij);
                let mode_arc = match dst {
                    Some(d0) => modes.get(&d0).map(|m| m.as_str()).unwrap_or("arc") == "arc",
                    None => true,
                };
                if mode_arc {
                    let size = field_of(ij, "size");
                    let fused = size.map(|sz| {
                        dead_by_size
                            .get_mut(&sz)
                            .and_then(|lst| lst.pop())
                    });
                    if let Some(Some(dead)) = fused {
                        out_rev.push(Json::Object(inst(vec![
                            ("op", jstr("reusealloc")),
                            ("dst", Json::Int(dst.unwrap() as i128)),
                            ("dead", jint(dead)),
                            ("size", Json::Int(size.unwrap() as i128)),
                            (
                                "span",
                                get(ij, "span").cloned().unwrap_or(Json::Null),
                            ),
                        ])));
                        for dv in &defs {
                            live.remove(dv);
                        }
                        continue;
                    }
                }
            }
            // Drops for non-escaping last uses (emitted after inst, forward)
            for u in &uses {
                if esc.contains(u) || live.contains(u) || escaped.contains(u) {
                    continue;
                }
                if arc(*u) {
                    out_rev.push(jobj(vec![("op", jstr("drop")), ("val", jint(*u))]));
                    if let Some(sz) = sizes.get(u) {
                        dead_by_size.entry(*sz).or_default().push(*u);
                    }
                }
            }
            out_rev.push(ij.clone());
            // Dups for consuming uses that stay live (emitted before inst)
            for u in &consuming {
                if arc(*u) && live.contains(u) {
                    out_rev.push(jobj(vec![("op", jstr("dup")), ("val", jint(*u))]));
                }
            }
            escaped.extend(esc.iter().copied());
            for dv in &defs {
                live.remove(dv);
            }
            live.extend(uses.iter().copied());
        }
        out_rev.reverse();
        blk.insts = out_rev;
    }
}

pub fn run_fuel_pass(fn_: &mut RirFn) {
    let mut metered: Vec<i64> = vec![fn_.entry];
    for (_, blk) in fn_.blocks.iter() {
        let term = &blk.term;
        if term_kind(term) == "jump" {
            let back = matches!(get(term, "back"), Some(Json::Bool(true)));
            if back {
                if let Some(to) = i64_of(get(term, "to")) {
                    if !metered.contains(&to) {
                        metered.push(to);
                    }
                }
            }
        }
    }
    for bid in metered {
        let blk = match fn_.blocks.iter_mut().find(|(b, _)| *b == bid) {
            Some((_, blk)) => blk,
            None => continue,
        };
        let cost = std::cmp::max(1, blk.insts.len() as i64);
        if !blk.insts.is_empty() && op_of(&blk.insts[0]) == "fueltick" {
            continue;
        }
        blk.insts.insert(
            0,
            Json::Object(inst(vec![
                ("op", jstr("fueltick")),
                ("cost", jint(cost)),
                ("span", Json::Null),
            ])),
        );
    }
}
