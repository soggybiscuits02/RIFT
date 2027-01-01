//! Scalar fast-path: `_SCALAR_CTYPE`, `_reachable_blocks`,
//! `_scalar_sig_type`, `_sc_*` helpers, `_compute_scalar`,
//! `_scalar_check`, `_scalar_impl`, `_scalar_inst`,
//! `_scalar_adapter` — direct port of cgen.py's scalar section.

use std::collections::{HashMap, HashSet};

use rift_core::ast::{CasePayload, Stmt, TyArg};
use rift_core::json::{py_float_repr, Json};
use rift_core::types::{FnSig, Ty};
use rift_rir::{RirBlock, RirFn};

use crate::{c_str, ig, ii, ii_opt, term_get, term_kind, CGen};
use crate::sy;

pub fn scalar_ctype(kind: &str) -> &'static str {
    match kind {
        "i64" => "int64_t",
        "u64" => "uint64_t",
        "f64" => "double",
        "bool" => "int",
        "u8" => "uint8_t",
        "i32" => "int32_t",
        "u32" => "uint32_t",
        "ul_i64" => "UL_i64 *",
        "ul_u64" => "UL_u64 *",
        "ul_f64" => "UL_f64 *",
        "ul_u8" => "UL_u8 *",
        "ul_i32" => "UL_i32 *",
        "ul_u32" => "UL_u32 *",
        "void" => "void",
        _ => "int64_t",
    }
}

const CMP_OPS: [&str; 6] = ["==", "!=", "<", "<=", ">", ">="];

/// `_reachable_blocks`
pub fn reachable_blocks(fn_: &RirFn) -> HashSet<i64> {
    let mut reach: HashSet<i64> = HashSet::new();
    let mut stack: Vec<i64> = vec![fn_.entry];
    while let Some(b) = stack.pop() {
        if reach.contains(&b) {
            continue;
        }
        let blk = match fn_.block(b) {
            Some(x) => x,
            None => continue,
        };
        reach.insert(b);
        match term_kind(&blk.term) {
            "jump" => {
                if let Some(to) = term_get(&blk.term, "to").and_then(json_int) {
                    stack.push(to);
                }
            }
            "branch" => {
                for k in ["then", "else"] {
                    if let Some(t) = term_get(&blk.term, k).and_then(json_int) {
                        stack.push(t);
                    }
                }
            }
            _ => {}
        }
    }
    reach
}

pub fn json_int(v: &Json) -> Option<i64> {
    match v {
        Json::Int(i) => Some(*i as i64),
        _ => None,
    }
}

/// `_scalar_sig_type`
pub fn scalar_sig_type(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Int(signed, 64) => Some(if *signed { "i64" } else { "u64" }),
        Ty::Float(64) => Some("f64"),
        Ty::Bool => Some("bool"),
        Ty::Void => Some("void"),
        _ => None,
    }
}

/// Unboxed-list element kind for a scalar `Ty` (i64/u64/f64/u8).
pub fn ul_elem_kind_of_ty(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Int(true, 64) => Some("i64"),
        Ty::Int(false, 64) => Some("u64"),
        Ty::Float(64) => Some("f64"),
        Ty::Int(false, 8) => Some("u8"),
        Ty::Int(true, 32) => Some("i32"),
        Ty::Int(false, 32) => Some("u32"),
        _ => None,
    }
}

pub fn ul_kind_of_elem(ek: &str) -> Option<&'static str> {
    match ek {
        "i64" => Some("ul_i64"),
        "u64" => Some("ul_u64"),
        "f64" => Some("ul_f64"),
        "u8" => Some("ul_u8"),
        "i32" => Some("ul_i32"),
        "u32" => Some("ul_u32"),
        _ => None,
    }
}

pub fn ul_kind_of_name(name: &str) -> Option<&'static str> {
    ul_kind_of_elem(name)
}

/// Elem kind ("i64"...) of an unboxed-list kind ("ul_i64"...).
pub fn ul_elem(ulk: &'static str) -> &'static str {
    match ulk {
        "ul_i64" => "i64",
        "ul_u64" => "u64",
        "ul_f64" => "f64",
        "ul_u8" => "u8",
        "ul_i32" => "i32",
        "ul_u32" => "u32",
        _ => "i64",
    }
}

pub fn is_ul_kind(k: &str) -> bool {
    k.starts_with("ul_")
}

/// Unboxed-list kind for a param: `~[T]` (own "~") with scalar elem
/// T. Heap `[T]` params stay boxed — their mutations are visible
/// through the shared Val list and cannot be reproduced by a
/// by-value unboxed copy without tracking every alias.
pub fn ul_sig_kind(p: &(String, Ty, String, bool)) -> Option<&'static str> {
    if p.2 != "~" {
        return None;
    }
    match &p.1 {
        // Narrow elem params (~[u8]/~[i32]/~[u32]) use wide UL_i64
        // storage: boxed callers may legitimately hold out-of-range
        // values (widths are checker-level), and wide storage (plus
        // exact writeback) preserves them — narrow param storage
        // would truncate or trap where the interpreter runs fine.
        // Narrow locals keep narrow storage via proven stores.
        Ty::List(e) => ul_elem_kind_of_ty(e)
            .and_then(ul_kind_of_elem)
            .map(|k| if is_narrow_ul(k) { "ul_i64" } else { k }),
        _ => None,
    }
}

/// Scalar-path signature kind for a param: plain scalar or unboxed list.
pub fn sig_kind(p: &(String, Ty, String, bool)) -> Option<&'static str> {
    scalar_sig_type(&p.1).or_else(|| ul_sig_kind(p))
}

/// Like `sig_kind`, but recovers the `~` of the `xs: ~[i64]`
/// spelling from the decl: `FnSig` own only mirrors `Param.own`
/// (the `~xs:` spelling), while the type-position `~` lives on
/// the decl param's `TyRef`.
pub fn param_sig_kind(
    sig: &FnSig,
    idx: usize,
    p: &(String, Ty, String, bool),
) -> Option<&'static str> {
    if let Some(k) = sig_kind(p) {
        return Some(k);
    }
    let decl = sig.decl.as_ref()?;
    let dp = decl.params.get(idx)?;
    let own_ok = if !dp.own.is_empty() {
        dp.own == "~"
    } else {
        dp.ty.as_ref().map(|t| t.own == "~").unwrap_or(false)
    };
    if !own_ok {
        return None;
    }
    match &p.1 {
        Ty::List(e) => ul_elem_kind_of_ty(e)
            .and_then(ul_kind_of_elem)
            .map(|k| if is_narrow_ul(k) { "ul_i64" } else { k }),
        _ => None,
    }
}

pub fn ul_const_fits(cv: &Json, ek: &str) -> bool {
    match ek {
        "i64" => matches!(cv, Json::Int(i) if sc_fits(*i, "i64")),
        "u64" => matches!(cv, Json::Int(i) if sc_fits(*i, "u64")),
        "f64" => matches!(cv, Json::Int(_) | Json::Float(_)),
        "u8" => matches!(cv, Json::Int(i) if *i >= 0 && *i <= 255),
        "i32" => matches!(cv, Json::Int(i) if *i >= -2147483648 && *i <= 2147483647),
        "u32" => matches!(cv, Json::Int(i) if *i >= 0 && *i <= 4294967295),
        _ => false,
    }
}

/// Can register type `t` feed an unboxed list of elem kind `ek`?
pub fn ul_elem_ok(t: &RegType, ek: &str) -> bool {
    match t {
        RegType::Kind(k) => *k == ek,
        RegType::Const(cv) => ul_const_fits(cv, ek),
    }
}

/// Index/length register: i64/u64/u8 kind or an int const.
pub fn int_reg_ok(t: &RegType) -> bool {
    match t {
        RegType::Kind(k) => matches!(*k, "i64" | "u64" | "u8" | "i32" | "u32"),
        RegType::Const(cv) => matches!(cv, Json::Int(_)),
    }
}

/// Collect `name -> ul kind` seeds from `let` annotations with
/// list-of-scalar types (`x: [i64]`, `x: ~[i64]`). Seeding is only
/// a hint: the scalar analysis still validates every store/use, so
/// a wrong seed can only miss the fast path, never miscompile.
/// Conflicting annotations for one name drop the seed.
pub fn collect_let_seeds(
    stmts: &[Stmt],
    map: &mut HashMap<String, &'static str>,
    bad: &mut HashSet<String>,
) {
    for s in stmts {
        if s.kind == "let" {
            if let Some(ty) = &s.ty {
                if ty.name == "list" {
                    if let Some(TyArg::Ref(inner)) = ty.args.first() {
                        if let Some(ulk) = ul_kind_of_name(&inner.name) {
                            match map.get(&s.name) {
                                Some(&e) if e == ulk => {}
                                Some(_) => {
                                    bad.insert(s.name.clone());
                                }
                                None => {
                                    map.insert(s.name.clone(), ulk);
                                }
                            }
                        }
                    }
                }
            }
        }
        collect_let_seeds(&s.then, map, bad);
        collect_let_seeds(&s.els, map, bad);
        for c in &s.cases {
            if let CasePayload::Block(b) = &c.payload {
                collect_let_seeds(b, map, bad);
            }
        }
    }
}

pub fn sc_fits(v: i128, kind: &str) -> bool {
    match kind {
        "i64" => v >= -(1i128 << 63) && v <= (1i128 << 63) - 1,
        "u64" => v >= 0 && v < (1i128 << 64),
        _ => false,
    }
}

/// A register type in the scalar analysis: a plain kind string or
/// a `("const", value)` tuple.
#[derive(Clone, Debug)]
pub enum RegType {
    Kind(&'static str),
    Const(Json),
}

pub fn reg_eq(a: &RegType, b: &RegType) -> bool {
    match (a, b) {
        (RegType::Kind(x), RegType::Kind(y)) => x == y,
        (RegType::Const(x), RegType::Const(y)) => const_eq(x, y),
        _ => false,
    }
}

/// Python `==` between an int and a float const value (exact).
fn const_eq(x: &Json, y: &Json) -> bool {
    match (x, y) {
        (Json::Int(a), Json::Int(b)) => a == b,
        (Json::Float(a), Json::Float(b)) => a == b,
        (Json::Int(a), Json::Float(b)) | (Json::Float(b), Json::Int(a)) => {
            let f = *b;
            if !f.is_finite() || f.fract() != 0.0 {
                return false;
            }
            if f < -1.7e38 || f > 1.7e38 {
                return false;
            }
            (f as i128) == *a
        }
        _ => x == y,
    }
}

/// `_sc_const_kind`
pub fn sc_const_kind(v: &Json) -> Option<&'static str> {
    match v {
        Json::Bool(_) => Some("bool"),
        Json::Int(i) => {
            if sc_fits(*i, "i64") {
                Some("i64")
            } else if sc_fits(*i, "u64") {
                Some("u64")
            } else {
                None
            }
        }
        Json::Float(_) => Some("f64"),
        _ => None,
    }
}

/// `_sc_unify_kind`
pub fn sc_unify_kind(kind: &str, v: &Json) -> Option<&'static str> {
    match kind {
        "i64" | "u64" => match v {
            Json::Int(i) if sc_fits(*i, kind) => Some(if kind == "i64" { "i64" } else { "u64" }),
            _ => None,
        },
        "f64" => match v {
            Json::Int(_) | Json::Float(_) => Some("f64"),
            _ => None,
        },
        "bool" => match v {
            Json::Bool(_) => Some("bool"),
            _ => None,
        },
        "u8" => match v {
            Json::Int(i) if *i >= 0 && *i <= 255 => Some("u8"),
            _ => None,
        },
        "i32" => match v {
            Json::Int(i) if *i >= -2147483648 && *i <= 2147483647 => Some("i32"),
            _ => None,
        },
        "u32" => match v {
            Json::Int(i) if *i >= 0 && *i <= 4294967295 => Some("u32"),
            _ => None,
        },
        _ => None,
    }
}

/// Narrow elem kinds promote to i64 in scalar arithmetic: RIFT
/// runtime integers are i64-domain (narrow types are range hints,
/// values are not masked), so `u8 + u8` must not wrap at 8 bits.
pub fn sc_promote(k: &'static str) -> &'static str {
    match k {
        "u8" | "i32" | "u32" => "i64",
        _ => k,
    }
}

/// Unboxed-list kind backed by narrow storage (vs i64/u64/f64 wide).
pub fn is_narrow_ul(k: &str) -> bool {
    matches!(k, "ul_u8" | "ul_i32" | "ul_u32")
}

/// Inclusive value range of an elem kind.
pub fn elem_range(ek: &str) -> (i128, i128) {
    match ek {
        "u8" => (0, 255),
        "i32" => (-2147483648, 2147483647),
        "u32" => (0, 4294967295),
        "u64" => (0, (1i128 << 64) - 1),
        "f64" => (i128::MIN, i128::MAX),
        _ => (-(1i128 << 63), (1i128 << 63) - 1),
    }
}

/// Hull-join a register range; true when it grew.
pub fn range_join(map: &mut HashMap<i64, (i128, i128)>, k: i64, r: (i128, i128)) -> bool {
    match map.get_mut(&k) {
        Some(cur) => {
            let lo = cur.0.min(r.0);
            let hi = cur.1.max(r.1);
            if lo != cur.0 || hi != cur.1 {
                *cur = (lo, hi);
                true
            } else {
                false
            }
        }
        None => {
            map.insert(k, r);
            true
        }
    }
}

/// Hull-join a slot range; true when it grew.
pub fn range_join_slot(
    map: &mut HashMap<String, (i128, i128)>,
    k: &str,
    r: (i128, i128),
) -> bool {
    match map.get_mut(k) {
        Some(cur) => {
            let lo = cur.0.min(r.0);
            let hi = cur.1.max(r.1);
            if lo != cur.0 || hi != cur.1 {
                *cur = (lo, hi);
                true
            } else {
                false
            }
        }
        None => {
            map.insert(k.to_string(), r);
            true
        }
    }
}

/// Integer-typed source that may feed a widened (ul_i64) slot.
pub fn int_source_ok(t: &RegType) -> bool {
    match t {
        RegType::Kind(k) => matches!(*k, "i64" | "u64" | "u8" | "i32" | "u32"),
        RegType::Const(cv) => matches!(cv, Json::Int(_)),
    }
}

/// A store into narrow storage is proven when the source is a
/// same-kind register, an in-range const, or a tracked range fully
/// inside the elem range. Anything else widens the slot to ul_i64.
pub fn store_proven(
    src: i64,
    ek: &str,
    regtypes: &HashMap<i64, RegType>,
    regrange: &HashMap<i64, (i128, i128)>,
) -> bool {
    match regtypes.get(&src) {
        Some(RegType::Kind(k)) if *k == ek => true,
        Some(RegType::Const(Json::Int(v))) => {
            let (lo, hi) = elem_range(ek);
            *v >= lo && *v <= hi
        }
        _ => match regrange.get(&src) {
            Some(&(lo, hi)) => {
                let (elo, ehi) = elem_range(ek);
                lo >= elo && hi <= ehi
            }
            None => false,
        },
    }
}

/// `_sc_unify`
pub fn sc_unify(ta: &RegType, tb: &RegType) -> Option<&'static str> {
    match (ta, tb) {
        (RegType::Const(va), RegType::Const(vb)) => {
            if matches!(va, Json::Float(_)) || matches!(vb, Json::Float(_)) {
                return Some("f64");
            }
            let (ia, ib) = match (va, vb) {
                (Json::Int(a), Json::Int(b)) => (*a, *b),
                _ => return None,
            };
            if sc_fits(ia, "i64") && sc_fits(ib, "i64") {
                return Some("i64");
            }
            if sc_fits(ia, "u64") && sc_fits(ib, "u64") {
                return Some("u64");
            }
            None
        }
        (RegType::Const(va), RegType::Kind(k)) => sc_unify_kind(k, va),
        (RegType::Kind(k), RegType::Const(vb)) => sc_unify_kind(k, vb),
        (RegType::Kind(a), RegType::Kind(b)) => {
            if a == b {
                Some(a)
            } else {
                // Narrow kinds promote to i64 in arithmetic, so
                // i32/u32/u8 unify with i64 (result kind i64).
                let (pa, pb) = (sc_promote(a), sc_promote(b));
                if pa == pb && pa == "i64" {
                    Some("i64")
                } else {
                    None
                }
            }
        }
    }
}

/// `_sc_literal`
pub fn sc_literal(v: &Json) -> String {
    match v {
        Json::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        Json::Int(i) => {
            if sc_fits(*i, "i64") {
                format!("{}LL", i)
            } else {
                format!("{}ULL", i)
            }
        }
        Json::Float(f) => {
            let r = py_float_repr(*f);
            if r.contains('.') || r.contains('e') || r.contains('E') {
                r
            } else {
                format!("{}.0", r)
            }
        }
        _ => "0".to_string(),
    }
}

/// `_sc_unbox`
pub fn sc_unbox(v: &str, kind: &str, sym: &str) -> String {
    match kind {
        "i64" => format!("(int64_t){}->i", v),
        "u64" => format!("(uint64_t){}->i", v),
        "f64" => format!("({}->tag == T_FLOAT ? {}->f : (double){}->i)", v, v, v),
        "ul_i64" => format!("ul_from_val_i64({}, {})", v, sym),
        "ul_u64" => format!("ul_from_val_u64({}, {})", v, sym),
        "ul_f64" => format!("ul_from_val_f64({}, {})", v, sym),
        "ul_u8" => format!("ul_from_val_u8({}, {})", v, sym),
        "ul_i32" => format!("ul_from_val_i32({}, {})", v, sym),
        "ul_u32" => format!("ul_from_val_u32({}, {})", v, sym),
        _ => format!("({}->i != 0)", v),
    }
}

/// `_sc_box`
pub fn sc_box(v: &str, kind: &str) -> String {
    match kind {
        "i64" => format!("mk_int((int64_t)({}))", v),
        "u64" => format!("mk_int((int64_t)(uint64_t)({}))", v),
        "f64" => format!("mk_float((double)({}))", v),
        "u8" => format!("mk_int((int64_t)({}))", v),
        "i32" => format!("mk_int((int64_t)({}))", v),
        "u32" => format!("mk_int((int64_t)({}))", v),
        _ => format!("mk_bool({})", v),
    }
}

/// `_sc_zero`
pub fn sc_zero(kind: &str) -> &'static str {
    if kind == "f64" {
        "0.0"
    } else if kind.starts_with("ul_") {
        "NULL"
    } else {
        "0"
    }
}

/// One-block transfer for the scalar bounds-check elision analyses
/// (see `CGen::elided_insts`). Threads the guard set — `(arr_slot,
/// idx_slot)` pairs proven `idx < len(arr)` on entry — and the
/// nonneg-slot must-set through a block's insts, applying kills at
/// stores (slot rebind), calls (callee may mutate lists), and
/// unknown methods. List `push`/`slice`/`len` methods never shrink
/// a list or rebind a slot, so they preserve guards. Optionally
/// collects positions of indexget/indexset insts whose E150 check
/// is provably redundant (guard live + idx slot proven >= 0).
/// Returns (fallthrough guards, pending then-edge guards keyed by
/// cond reg, exit nonneg slots, elided inst positions).
#[allow(clippy::too_many_arguments)]
fn scan_elision_block(
    blk: &RirBlock,
    bid: i64,
    g_entry: &HashSet<(String, String)>,
    nn_entry: &HashSet<String>,
    reg_slot: &HashMap<i64, String>,
    reg_lenobj: &HashMap<i64, i64>,
    reg_binop: &HashMap<i64, (String, i64, i64)>,
    def_pos: &HashMap<i64, (i64, i64)>,
    reg_const1: &HashSet<i64>,
    collect: bool,
) -> (
    HashSet<(String, String)>,
    HashMap<i64, (String, String)>,
    HashSet<String>,
    Vec<usize>,
    Vec<usize>,
) {
    let mut guards: HashSet<(String, String)> = g_entry.clone();
    let mut pending: HashMap<i64, (String, String)> = HashMap::new();
    let mut kill_pos: HashMap<String, i64> = HashMap::new();
    let mut kill_all_pos: i64 = -1;
    let mut nn_cur: HashSet<String> = nn_entry.clone();
    let mut reg_nn: HashSet<i64> = HashSet::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut incr_positions: Vec<usize> = Vec::new();
    for (pos, inst) in blk.insts.iter().enumerate() {
        let op = match ig(inst, "op") {
            Some(Json::Str(s)) => s.as_str(),
            _ => "",
        };
        let posi = pos as i64;
        match op {
            "store" => {
                if let Some(Json::Str(s)) = ig(inst, "slot") {
                    let s = s.as_str();
                    guards.retain(|(a, i)| a.as_str() != s && i.as_str() != s);
                    pending.retain(|_, g| g.0.as_str() != s && g.1.as_str() != s);
                    kill_pos.insert(s.to_string(), posi);
                    match ii_opt(inst, "src") {
                        Some(src) if reg_nn.contains(&src) => {
                            nn_cur.insert(s.to_string());
                        }
                        _ => {
                            nn_cur.remove(s);
                        }
                    }
                }
            }
            "call" => {
                guards.clear();
                pending.clear();
                kill_all_pos = posi;
            }
            "method" => {
                let mname = match ig(inst, "method") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                if mname == "len" {
                    if let Some(d) = ii_opt(inst, "dst") {
                        reg_nn.insert(d);
                    }
                }
                if mname != "len" && mname != "push" && mname != "slice" {
                    guards.clear();
                    pending.clear();
                    kill_all_pos = posi;
                }
            }
            "const" => {
                if let Some(d) = ii_opt(inst, "dst") {
                    if matches!(ig(inst, "val"), Some(Json::Int(v)) if *v >= 0) {
                        reg_nn.insert(d);
                    }
                }
            }
            "load" => {
                if let (Some(d), Some(Json::Str(s))) =
                    (ii_opt(inst, "dst"), ig(inst, "slot"))
                {
                    if nn_cur.contains(s.as_str()) {
                        reg_nn.insert(d);
                    }
                }
            }
            "len" => {
                if let Some(d) = ii_opt(inst, "dst") {
                    reg_nn.insert(d);
                }
            }
            "binop" => {
                if let Some(d) = ii_opt(inst, "dst") {
                    let bin = match ig(inst, "bin") {
                        Some(Json::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    if (bin == "+" || bin == "*")
                        && ii_opt(inst, "a").map(|a| reg_nn.contains(&a)).unwrap_or(false)
                        && ii_opt(inst, "b").map(|b| reg_nn.contains(&b)).unwrap_or(false)
                    {
                        reg_nn.insert(d);
                    }
                    if let Some((bbin, a, b)) = reg_binop.get(&d) {
                        // Loop-counter increment: under a live guard
                        // for this slot, idx < len (and idx >= 0), so
                        // idx + 1 cannot overflow i64.
                        if collect && bbin.as_str() == "+" && reg_const1.contains(b) {
                            if let Some(s2) = reg_slot.get(a) {
                                if nn_cur.contains(s2.as_str())
                                    && guards
                                        .iter()
                                        .any(|(_, i)| i.as_str() == s2.as_str())
                                {
                                    incr_positions.push(pos);
                                }
                            }
                        }
                        let pair = if bbin.as_str() == "<" {
                            Some((*a, *b))
                        } else if bbin.as_str() == ">" {
                            Some((*b, *a))
                        } else {
                            None
                        };
                        if let Some((idx_reg, len_reg)) = pair {
                            if let (Some(s_idx), Some(len_obj)) =
                                (reg_slot.get(&idx_reg), reg_lenobj.get(&len_reg))
                            {
                                if let Some(s_arr) = reg_slot.get(len_obj) {
                                    let dpos = |r: i64| -> i64 {
                                        match def_pos.get(&r) {
                                            Some((db, dp)) if *db == bid => *dp,
                                            _ => -1,
                                        }
                                    };
                                    let k_arr = std::cmp::max(
                                        kill_all_pos,
                                        kill_pos.get(s_arr.as_str()).cloned().unwrap_or(-1),
                                    );
                                    let k_idx = std::cmp::max(
                                        kill_all_pos,
                                        kill_pos.get(s_idx.as_str()).cloned().unwrap_or(-1),
                                    );
                                    let ok_arr = (k_arr < 0 || k_arr < dpos(*len_obj))
                                        && (k_arr < 0 || k_arr < dpos(len_reg));
                                    let ok_idx = k_idx < 0 || k_idx < dpos(idx_reg);
                                    if ok_arr && ok_idx {
                                        pending.insert(d, (s_arr.clone(), s_idx.clone()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "indexget" | "indexset" => {
                if collect {
                    if let (Some(arr), Some(idx)) =
                        (ii_opt(inst, "arr"), ii_opt(inst, "idx"))
                    {
                        if let (Some(s_arr), Some(s_idx)) =
                            (reg_slot.get(&arr), reg_slot.get(&idx))
                        {
                            if nn_cur.contains(s_idx.as_str())
                                && guards.contains(&(s_arr.clone(), s_idx.clone()))
                            {
                                positions.push(pos);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (guards, pending, nn_cur, positions, incr_positions)
}

/// Precomputed analyses threaded into `scalar_inst` emission.
struct ScalarEmitCtx<'a> {
    /// (bid, inst_idx) positions allowed to skip the E150 check
    /// (see `CGen::elided_insts`).
    elided: &'a HashSet<(i64, usize)>,
    /// (bid, inst_idx) of `idx + 1` binops whose overflow check is
    /// redundant under a live guard (see `CGen::elided_insts`).
    incr_safe: &'a HashSet<(i64, usize)>,
    /// slot -> (lo_reg, hi_reg, incl) for fused range loops: the
    /// slot's `range` list is never materialized; len/indexget on
    /// it compute from the bound regs directly.
    fused: &'a HashMap<String, (i64, i64, bool)>,
    /// `range` dst regs suppressed by fusion.
    fused_range_regs: &'a HashSet<i64>,
    /// load dst reg -> slot (single-def regs).
    reg_slot: &'a HashMap<i64, String>,
}

fn push_virtual_len(l: &mut Vec<String>, dst: i64, lo: i64, hi: i64, incl: bool) {
    l.push(format!(
        "    v{} = (int64_t)v{} - (int64_t)v{} + {};",
        dst,
        hi,
        lo,
        if incl { 1 } else { 0 }
    ));
    l.push(format!("    if (v{} < 0) v{} = 0;", dst, dst));
}

pub struct ScalarMeta {
    pub params: Vec<&'static str>,
    pub ret: &'static str,
    pub regtypes: HashMap<i64, RegType>,
    pub slottypes: HashMap<String, &'static str>,
    /// Per-param: does this fn mutate the (unboxed-list) param?
    /// Drives copy-back in the Val* adapter. False for scalars.
    pub mutates: Vec<bool>,
}

impl<'a> CGen<'a> {
    pub fn compute_scalar(&mut self) {
        let mut eligible: HashSet<String> = HashSet::new();
        for (qname, sig) in self.prog.fns.iter() {
            let fn_ = match self.fn_get(qname) {
                Some(f) => f,
                None => continue,
            };
            if fn_.extern_sym.is_some() {
                continue;
            }
            if scalar_sig_type(&sig.ret).is_none() {
                continue;
            }
            if sig
                .params
                .iter()
                .enumerate()
                .any(|(i, p)| param_sig_kind(sig, i, p).is_none())
            {
                continue;
            }
            eligible.insert(qname.clone());
        }
        let mut metas: HashMap<String, ScalarMeta> = HashMap::new();
        // Retry failures across outer iterations: a fn analysed
        // before its callee (sorted order) can fail spuriously when
        // the check needs the callee's meta (e.g. narrow->wide call
        // widening reads the callee's mutates vector). Each round
        // sees the previous round's complete metas; rounds repeat
        // until the eligible set and mutates vectors are stable.
        let mut candidates: Vec<String> = eligible.iter().cloned().collect();
        candidates.sort();
        for _iter in 0..10 {
            let prev_mut: HashMap<String, Vec<bool>> = metas
                .iter()
                .map(|(q, m)| (q.clone(), m.mutates.clone()))
                .collect();
            let prev_eligible = eligible.clone();
            let mut next_metas: HashMap<String, ScalarMeta> = HashMap::new();
            for qname in &candidates {
                if let Some(meta) = self.scalar_check(qname, &eligible, &metas) {
                    next_metas.insert(qname.clone(), meta);
                }
            }
            let cur_mut: HashMap<String, Vec<bool>> = next_metas
                .iter()
                .map(|(q, m)| (q.clone(), m.mutates.clone()))
                .collect();
            eligible = next_metas.keys().cloned().collect();
            metas = next_metas;
            if eligible == prev_eligible && cur_mut == prev_mut {
                break;
            }
        }
        self.uses_ul = metas.values().any(|m| {
            m.params.iter().any(|k| is_ul_kind(k))
                || m.slottypes.values().any(|k| is_ul_kind(k))
                || m
                    .regtypes
                    .values()
                    .any(|t| matches!(t, RegType::Kind(k) if is_ul_kind(k)))
        });
        self.scalar = metas;
    }

    fn scalar_check(
        &self,
        qname: &str,
        eligible: &HashSet<String>,
        metas: &HashMap<String, ScalarMeta>,
    ) -> Option<ScalarMeta> {
        // Narrow-storage widening retry (bet 2): when a narrow seeded
        // slot has a store that is not provably in-range, re-analyse
        // with that slot widened to ul_i64 storage (still unboxed,
        // always value-correct). Bounded by the number of slots.
        let mut overrides: HashMap<String, &'static str> = HashMap::new();
        for _ in 0..16 {
            let mut invalid: Vec<String> = Vec::new();
            match self.scalar_check_inner(qname, eligible, metas, &overrides, &mut invalid) {
                Some(meta) => return Some(meta),
                None => {
                    if invalid.is_empty() {
                        return None;
                    }
                    for slot in invalid {
                        overrides.insert(slot, "ul_i64");
                    }
                }
            }
        }
        None
    }

    fn scalar_check_inner(
        &self,
        qname: &str,
        eligible: &HashSet<String>,
        metas: &HashMap<String, ScalarMeta>,
        overrides: &HashMap<String, &'static str>,
        invalid: &mut Vec<String>,
    ) -> Option<ScalarMeta> {
        let sig = self.prog.fns.get(qname)?;
        let fn_ = self.fn_get(qname)?;
        if fn_.extern_sym.is_some() {
            return None;
        }
        if let Some(decl) = &sig.decl {
            if !decl.reqs.is_empty() || !decl.enss.is_empty() || decl.is_async {
                return None;
            }
        }
        let mut pk: Vec<&'static str> = Vec::new();
        for (i, p) in sig.params.iter().enumerate() {
            pk.push(param_sig_kind(sig, i, p)?);
        }
        let rk = scalar_sig_type(&sig.ret)?;
        let param_slots = &fn_.param_slots;
        if param_slots.len() != pk.len() {
            return None;
        }
        let mut slottypes: HashMap<String, &'static str> = HashMap::new();
        for (s, k) in param_slots.iter().zip(pk.iter()) {
            slottypes.insert(s.clone(), k);
        }
        // Seed local slots from `let x: [T]` / `x: ~[T]` annotations
        // (slot names are `x#<n>`; the analysis still validates).
        let mut seeded_slots: Vec<String> = Vec::new();
        if let Some(decl) = &sig.decl {
            let mut seedmap: HashMap<String, &'static str> = HashMap::new();
            let mut seed_bad: HashSet<String> = HashSet::new();
            collect_let_seeds(&decl.body, &mut seedmap, &mut seed_bad);
            for slot in &fn_.slots {
                let name = slot.split('#').next().unwrap_or("");
                if seed_bad.contains(name) {
                    continue;
                }
                if let Some(k) = seedmap.get(name) {
                    let kk = overrides.get(slot).cloned().unwrap_or(*k);
                    slottypes.entry(slot.clone()).or_insert(kk);
                    seeded_slots.push(slot.clone());
                }
            }
        }
        // Param-taint for adapter copy-back: param i's taint bit
        // flows through loads/stores/calls; push/indexset on a
        // tainted reg marks that param mutated.
        let np = pk.len();
        let mut reg_taint: HashMap<i64, Vec<bool>> = HashMap::new();
        let mut slot_taint: HashMap<String, Vec<bool>> = HashMap::new();
        for (i, s) in param_slots.iter().enumerate() {
            let mut v = vec![false; np];
            if i < np {
                v[i] = true;
            }
            slot_taint.insert(s.clone(), v);
        }
        let mut mutates = vec![false; np];
        let mut regtypes: HashMap<i64, RegType> = HashMap::new();
        // Reg kinds forced by slot adoption (bet 2): a list reg
        // flowing into a seeded/widened slot adopts the slot kind;
        // the defining arm (listlit) consults this map so later
        // passes do not clash with the adoption.
        let mut adopted: HashMap<i64, &'static str> = HashMap::new();
        // Range tracking for narrow-storage proofs (bet 2): reg/slot
        // hulls over i128 (see range_join).
        let mut regrange: HashMap<i64, (i128, i128)> = HashMap::new();
        let mut regslot: HashMap<i64, String> = HashMap::new();
        // (target reg, source reg) for every list store, resolved to
        // slots at validation time via regslot.
        let mut narrow_stores: Vec<(i64, i64)> = Vec::new();
        // Slot hulls for load ranges: loads copy the PREVIOUS pass's
        // snapshot (chaotic iteration; every snapshot is a sound
        // over-approx, unlike a within-pass copy).
        let mut slotrange_prev: HashMap<String, (i128, i128)> = HashMap::new();
        let mut slotrange_cur: HashMap<String, (i128, i128)> = HashMap::new();
        let mut slot_poison: HashSet<String> = HashSet::new();

        fn set_reg(regtypes: &mut HashMap<i64, RegType>, r: Option<i64>, t: RegType) -> bool {
            let r = match r {
                Some(r) => r,
                None => return false,
            };
            if regtypes.contains_key(&r) {
                return false;
            }
            regtypes.insert(r, t);
            true
        }
        fn reg_conflict(regtypes: &HashMap<i64, RegType>, r: Option<i64>, t: &RegType) -> bool {
            match r.and_then(|r| regtypes.get(&r)) {
                Some(old) => !reg_eq(old, t),
                None => false,
            }
        }

        let reach = reachable_blocks(fn_);
        let mut reach_sorted: Vec<i64> = reach.iter().cloned().collect();
        reach_sorted.sort();
        // insts in reachable-block order (Python iterates a set;
        // the analysis result is order-independent).
        let mut insts: Vec<&Json> = Vec::new();
        for b in &reach_sorted {
            if let Some(blk) = fn_.block(*b) {
                insts.extend(blk.insts.iter());
            }
        }
        let npass = insts.len() + fn_.blocks.len() + 4;
        for _pass in 0..npass {
            let mut changed = false;
            slotrange_cur.clear();
            slot_poison.clear();
            for inst in insts.iter() {
                let op = match ig(inst, "op") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                match op {
                    "const" => {
                        let v = ig(inst, "val").cloned().unwrap_or(Json::Null);
                        let t = match &v {
                            Json::Bool(_) => RegType::Kind("bool"),
                            Json::Int(_) | Json::Float(_) => RegType::Const(v.clone()),
                            Json::Null => RegType::Const(Json::Null),
                            _ => return None,
                        };
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &t) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, t) {
                            changed = true;
                        }
                        if let (Some(rv), Json::Int(iv)) = (r, &v) {
                            if range_join(&mut regrange, rv, (*iv, *iv)) {
                                changed = true;
                            }
                        }
                    }
                    "load" => {
                        let slot = match ig(inst, "slot") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
                        };
                        let st = match slottypes.get(&slot) {
                            Some(x) => *x,
                            None => continue,
                        };
                        let t = RegType::Kind(st);
                        let r = ii_opt(inst, "dst");
                        if let (Some(rv), Some(tt)) = (r, slot_taint.get(&slot).cloned()) {
                            reg_taint.insert(rv, tt);
                        }
                        if reg_conflict(&regtypes, r, &t) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, t) {
                            changed = true;
                        }
                        if let Some(rv) = r {
                            regslot.insert(rv, slot.clone());
                            if let Some(&rg) = slotrange_prev.get(&slot) {
                                if range_join(&mut regrange, rv, rg) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    "store" => {
                        let src = ii_opt(inst, "src");
                        let slot = match ig(inst, "slot") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
                        };
                        if let Some(sr) = src {
                            regslot.insert(sr, slot.clone());
                            if slot_poison.contains(&slot) {
                                // poisoned this pass: stays out of the snapshot
                            } else if let Some(&rg) = regrange.get(&sr) {
                                range_join_slot(&mut slotrange_cur, &slot, rg);
                            } else {
                                slot_poison.insert(slot.clone());
                                slotrange_cur.remove(&slot);
                            }
                        }
                        if let Some(srcreg) = src {
                            if let Some(t) = reg_taint.get(&srcreg).cloned() {
                                let e = slot_taint
                                    .entry(slot.clone())
                                    .or_insert_with(|| vec![false; np]);
                                for (i, bit) in t.iter().enumerate() {
                                    if *bit && i < e.len() {
                                        e[i] = true;
                                    }
                                }
                            }
                        }
                        let st = match src.and_then(|s| regtypes.get(&s)) {
                            Some(x) => x.clone(),
                            None => {
                                // Empty list literal (`alloc`) stored
                                // into a seeded ul slot: type reg from slot.
                                if let Some(sk) = slottypes.get(&slot).cloned() {
                                    if is_ul_kind(sk)
                                        && set_reg(&mut regtypes, src, RegType::Kind(sk))
                                    {
                                        changed = true;
                                    }
                                }
                                continue;
                            }
                        };
                        let cur = slottypes.get(&slot).cloned();
                        match st {
                            RegType::Const(cv) => {
                                let ck = match sc_const_kind(&cv) {
                                    Some(k) => k,
                                    None => return None,
                                };
                                match cur {
                                    None => {
                                        slottypes.insert(slot, ck);
                                        changed = true;
                                    }
                                    Some(curk) => {
                                        if sc_unify_kind(curk, &cv).is_none() {
                                            return None;
                                        }
                                    }
                                }
                            }
                            RegType::Kind(k) => match cur {
                                None => {
                                    slottypes.insert(slot, k);
                                    changed = true;
                                }
                                Some(curk) => {
                                    if curk != k {
                                        // Layout selection (bet 2): an
                                        // integer-family list reg stored
                                        // into a seeded/widened slot
                                        // adopts the slot kind — the
                                        // emitter allocates that storage
                                        // and final validation proves (or
                                        // widens) every store into it.
                                        let adopted_ok = matches!(
                                            curk,
                                            "ul_i64" | "ul_u8" | "ul_i32" | "ul_u32"
                                        ) && matches!(
                                            k,
                                            "ul_i64" | "ul_u8" | "ul_i32" | "ul_u32"
                                        );
                                        if adopted_ok {
                                            if let Some(sr) = src {
                                                if adopted.get(&sr).cloned() != Some(curk) {
                                                    adopted.insert(sr, curk);
                                                    changed = true;
                                                }
                                                regtypes.insert(sr, RegType::Kind(curk));
                                                // Wide list arriving in a
                                                // narrow slot (slice/range/
                                                // load): validate its elem
                                                // hull like any other store.
                                                if is_narrow_ul(curk) {
                                                    narrow_stores.push((sr, sr));
                                                }
                                            }
                                        } else {
                                            return None;
                                        }
                                    }
                                }
                            },
                        }
                    }
                    "binop" => {
                        let a = ii_opt(inst, "a");
                        let b = ii_opt(inst, "b");
                        let ta = a.and_then(|x| regtypes.get(&x)).cloned();
                        let tb = b.and_then(|x| regtypes.get(&x)).cloned();
                        let (ta, tb) = match (ta, tb) {
                            (Some(x), Some(y)) => (x, y),
                            _ => continue,
                        };
                        if matches!(&ta, RegType::Kind(k) if is_ul_kind(k))
                            || matches!(&tb, RegType::Kind(k) if is_ul_kind(k))
                        {
                            return None;
                        }
                        let bop = match ig(inst, "bin") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
                        };
                        let t: &'static str = if CMP_OPS.contains(&bop.as_str()) {
                            match sc_unify(&ta, &tb) {
                                Some(_) => "bool",
                                None => return None,
                            }
                        } else if bop == "and" || bop == "or" {
                            let ka = match &ta {
                                RegType::Kind(k) => *k,
                                RegType::Const(_) => "bool",
                            };
                            let kb = match &tb {
                                RegType::Kind(k) => *k,
                                RegType::Const(_) => "bool",
                            };
                            if ka != "bool" || kb != "bool" {
                                return None;
                            }
                            "bool"
                        } else if ["+", "-", "*", "/", "%"].contains(&bop.as_str()) {
                            match sc_unify(&ta, &tb) {
                                Some(k) if ["i64", "u64", "f64", "i32", "u32", "u8"].contains(&k) => sc_promote(k),
                                _ => return None,
                            }
                        } else {
                            return None;
                        };
                        let rt = RegType::Kind(t);
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                        if let Some(rv) = r {
                            let ra = a.and_then(|x| regrange.get(&x)).cloned();
                            let rb = b.and_then(|x| regrange.get(&x)).cloned();
                            let rr: Option<(i128, i128)> = match bop.as_str() {
                                "+" => match (ra, rb) {
                                    (Some(x), Some(y)) => Some((x.0 + y.0, x.1 + y.1)),
                                    _ => None,
                                },
                                "-" => match (ra, rb) {
                                    (Some(x), Some(y)) => Some((x.0 - y.1, x.1 - y.0)),
                                    _ => None,
                                },
                                "*" => match (ra, rb) {
                                    (Some(x), Some(y)) => {
                                        let p = [x.0 * y.0, x.0 * y.1, x.1 * y.0, x.1 * y.1];
                                        Some((*p.iter().min().unwrap(), *p.iter().max().unwrap()))
                                    }
                                    _ => None,
                                },
                                "%" => match (ra, rb) {
                                    // Only once the dividend range is
                                    // known: guessing a wide hull from
                                    // a missing operand would poison
                                    // the reg (joins never shrink).
                                    (Some(x), Some(y)) if y.0 == y.1 && y.0 > 0 => {
                                        let m = y.0 - 1;
                                        if x.0 >= 0 {
                                            Some((0, m))
                                        } else {
                                            Some((-m, m))
                                        }
                                    }
                                    _ => None,
                                },
                                _ => None,
                            };
                            if let Some(rr) = rr {
                                if range_join(&mut regrange, rv, rr) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    "unop" => {
                        let a = ii_opt(inst, "a");
                        let ta = match a.and_then(|x| regtypes.get(&x)) {
                            Some(x) => x.clone(),
                            None => continue,
                        };
                        let k: &'static str = match &ta {
                            RegType::Kind(k) => *k,
                            RegType::Const(cv) => match sc_const_kind(cv) {
                                Some(k) => k,
                                None => return None,
                            },
                        };
                        let un = match ig(inst, "un") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
                        };
                        let t: &'static str = if un == "!" {
                            if k != "bool" {
                                return None;
                            }
                            "bool"
                        } else if un == "-" {
                            if k == "i64" || k == "f64" {
                                k
                            } else if matches!(k, "i32" | "u32" | "u8") {
                                "i64"
                            } else {
                                return None;
                            }
                        } else {
                            return None;
                        };
                        let rt = RegType::Kind(t);
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                    }
                    "call" => {
                        let callee = match ig(inst, "callee") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
                        };
                        let propagate = matches!(ig(inst, "propagate"), Some(Json::Bool(true)));
                        let presult = matches!(ig(inst, "presult"), Some(Json::Bool(true)));
                        if propagate || presult {
                            return None;
                        }
                        if callee == "std::print" {
                            // Scalar print: box the single scalar arg at
                            // the call site (call_print). UL-typed or
                            // null args disqualify: the boxed fallback
                            // preserves Val* print semantics exactly.
                            let pargs = crate::iarr(inst, "args");
                            if pargs.len() != 1 {
                                return None;
                            }
                            let ar = pargs[0].as_int().map(|v| v as i64);
                            let at = match ar.and_then(|r| regtypes.get(&r)).cloned() {
                                Some(t) => t,
                                None => continue,
                            };
                            let ok = match &at {
                                RegType::Kind(k) => {
                                    matches!(*k, "i64" | "u64" | "f64" | "bool" | "u8")
                                }
                                RegType::Const(cv) => !matches!(cv, Json::Null),
                            };
                            if !ok {
                                return None;
                            }
                            continue;
                        }
                        if !eligible.contains(&callee) {
                            return None;
                        }
                        let csig = match self.prog.fns.get(&callee) {
                            Some(x) => x,
                            None => return None,
                        };
                        let mut cpk: Vec<&'static str> = Vec::new();
                        for (i, p) in csig.params.iter().enumerate() {
                            match param_sig_kind(&csig, i, p) {
                                Some(k) => cpk.push(k),
                                None => return None,
                            }
                        }
                        let crk = match scalar_sig_type(&csig.ret) {
                            Some(k) => k,
                            None => return None,
                        };
                        let args = crate::iarr(inst, "args");
                        if args.len() != cpk.len() {
                            return None;
                        }
                        let mut ready = true;
                        for (j, (av, want)) in args.iter().zip(cpk.iter()).enumerate() {
                            let ta = av.as_int().map(|v| v as i64).and_then(|x| regtypes.get(&x));
                            let ta = match ta {
                                Some(x) => x,
                                None => {
                                    ready = false;
                                    break;
                                }
                            };
                            match ta {
                                RegType::Const(cv) => {
                                    if sc_unify_kind(want, cv).is_none() {
                                        return None;
                                    }
                                }
                                RegType::Kind(k) => {
                                    if k != want {
                                        // Narrow arg to wide param: the
                                        // emitter widens a copy
                                        // (ul_widen_*). Sound only when
                                        // the callee does not mutate that
                                        // param — mutations must remain
                                        // visible in the caller's storage,
                                        // which a widened copy cannot
                                        // write back exactly. Unknown
                                        // callee meta: wait (`ready=false`).
                                        let widenable =
                                            *want == "ul_i64" && is_narrow_ul(k);
                                        if !widenable {
                                            return None;
                                        }
                                        match metas.get(&callee) {
                                            Some(cm) => {
                                                if cm.mutates
                                                    .get(j)
                                                    .cloned()
                                                    .unwrap_or(false)
                                                {
                                                    return None;
                                                }
                                            }
                                            None => {
                                                ready = false;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !ready {
                            continue;
                        }
                        // Taint: passing a param-derived ul to a callee
                        // that mutates that param mutates ours too.
                        // Unknown (not-yet-analysed) callee: assume it
                        // mutates (the fixpoint refines this).
                        let cmut: Vec<bool> = match metas.get(&callee) {
                            Some(cm) => cm.mutates.clone(),
                            None => vec![true; cpk.len()],
                        };
                        for (j, av) in args.iter().enumerate() {
                            if j < cmut.len() && cmut[j] {
                                if let Some(ar) = av.as_int().map(|v| v as i64) {
                                    if let Some(t) = reg_taint.get(&ar).cloned() {
                                        for (i, bit) in t.iter().enumerate() {
                                            if *bit && i < mutates.len() {
                                                mutates[i] = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if crk != "void" {
                            let rt = RegType::Kind(crk);
                            let r = ii_opt(inst, "dst");
                            if reg_conflict(&regtypes, r, &rt) {
                                return None;
                            }
                            if set_reg(&mut regtypes, r, rt) {
                                changed = true;
                            }
                        }
                    }
                    "alloc" => {
                        // Typing arrives via `listlit` (same dst reg) or
                        // the store-seed rule (empty literal).
                    }
                    "listlit" => {
                        let elems = crate::iarr(inst, "elems");
                        let mut ek: Option<&'static str> = None;
                        let mut saw_float = false;
                        let mut saw_big = false;
                        let mut ready = true;
                        for e in elems {
                            let er = e.as_int().map(|v| v as i64);
                            let t = match er.and_then(|r| regtypes.get(&r)).cloned() {
                                Some(t) => t,
                                None => {
                                    ready = false;
                                    break;
                                }
                            };
                            match t {
                                RegType::Kind(k) => {
                                    if is_ul_kind(k) || k == "bool" {
                                        return None;
                                    }
                                    match ek {
                                        None => ek = Some(k),
                                        Some(e0) => {
                                            if e0 != k {
                                                return None;
                                            }
                                        }
                                    }
                                }
                                RegType::Const(cv) => {
                                    match &cv {
                                        Json::Float(_) => saw_float = true,
                                        Json::Int(i) => {
                                            if !sc_fits(*i, "i64") {
                                                saw_big = true;
                                            }
                                        }
                                        _ => return None,
                                    }
                                    if let Some(e0) = ek {
                                        if !ul_const_fits(&cv, e0) {
                                            return None;
                                        }
                                    }
                                }
                            }
                        }
                        if !ready {
                            continue;
                        }
                        let ek = match ek {
                            Some(k) => k,
                            None => {
                                if elems.is_empty() {
                                    continue;
                                }
                                if saw_float {
                                    "f64"
                                } else if saw_big {
                                    "u64"
                                } else {
                                    "i64"
                                }
                            }
                        };
                        let ulk = match ul_kind_of_elem(ek) {
                            Some(u) => u,
                            None => return None,
                        };
                        let r = ii_opt(inst, "dst");
                        let rt = match r.and_then(|rv| adopted.get(&rv)) {
                            Some(&ak) => RegType::Kind(ak),
                            None => RegType::Kind(ulk),
                        };
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                        if let Some(rv) = r {
                            for e in elems.iter() {
                                if let Some(er) = e.as_int().map(|v| v as i64) {
                                    narrow_stores.push((rv, er));
                                    if let Some(&erg) = regrange.get(&er) {
                                        if range_join(&mut regrange, rv, erg) {
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "indexget" => {
                        let arr = ii_opt(inst, "arr");
                        let at = match arr.and_then(|r| regtypes.get(&r)).cloned() {
                            Some(t) => t,
                            None => continue,
                        };
                        let ak = match &at {
                            RegType::Kind(k) if is_ul_kind(k) => *k,
                            _ => return None,
                        };
                        let it = match ii_opt(inst, "idx")
                            .and_then(|r| regtypes.get(&r))
                            .cloned()
                        {
                            Some(t) => t,
                            None => continue,
                        };
                        if !int_reg_ok(&it) {
                            return None;
                        }
                        let rt = RegType::Kind(ul_elem(ak));
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                        if let Some(rv) = r {
                            if let Some(arr_r) = arr.and_then(|x| regrange.get(&x)).cloned() {
                                if range_join(&mut regrange, rv, arr_r) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    "indexset" => {
                        let arr = ii_opt(inst, "arr");
                        let at = match arr.and_then(|r| regtypes.get(&r)).cloned() {
                            Some(t) => t,
                            None => continue,
                        };
                        let ak = match &at {
                            RegType::Kind(k) if is_ul_kind(k) => *k,
                            _ => return None,
                        };
                        let it = match ii_opt(inst, "idx")
                            .and_then(|r| regtypes.get(&r))
                            .cloned()
                        {
                            Some(t) => t,
                            None => continue,
                        };
                        if !int_reg_ok(&it) {
                            return None;
                        }
                        let vt = match ii_opt(inst, "val")
                            .and_then(|r| regtypes.get(&r))
                            .cloned()
                        {
                            Some(t) => t,
                            None => continue,
                        };
                        if let Some(ar2) = arr {
                            if let Some(vr) = ii_opt(inst, "val") {
                                narrow_stores.push((ar2, vr));
                            }
                        }
                        if !ul_elem_ok(&vt, ul_elem(ak))
                            && !(is_narrow_ul(ak) && int_source_ok(&vt))
                        {
                            return None;
                        }
                        if let Some(ar) = arr {
                            if let Some(t) = reg_taint.get(&ar).cloned() {
                                for (i, bit) in t.iter().enumerate() {
                                    if *bit && i < mutates.len() {
                                        mutates[i] = true;
                                    }
                                }
                            }
                        }
                    }
                    "len" => {
                        let ot = match ii_opt(inst, "obj")
                            .and_then(|r| regtypes.get(&r))
                            .cloned()
                        {
                            Some(t) => t,
                            None => continue,
                        };
                        match &ot {
                            RegType::Kind(k) if is_ul_kind(k) => {}
                            _ => return None,
                        }
                        let rt = RegType::Kind("i64");
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                    }
                    "method" => {
                        let obj = ii_opt(inst, "obj");
                        let ot = match obj.and_then(|r| regtypes.get(&r)).cloned() {
                            Some(t) => t,
                            None => continue,
                        };
                        let ak = match &ot {
                            RegType::Kind(k) if is_ul_kind(k) => *k,
                            _ => return None,
                        };
                        let mname = match ig(inst, "method") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => return None,
                        };
                        let args = crate::iarr(inst, "args");
                        match mname.as_str() {
                            "len" => {
                                if !args.is_empty() {
                                    return None;
                                }
                                let rt = RegType::Kind("i64");
                                let r = ii_opt(inst, "dst");
                                if reg_conflict(&regtypes, r, &rt) {
                                    return None;
                                }
                                if set_reg(&mut regtypes, r, rt) {
                                    changed = true;
                                }
                            }
                            "push" => {
                                if args.len() != 1 {
                                    return None;
                                }
                                let at = match args[0]
                                    .as_int()
                                    .map(|v| v as i64)
                                    .and_then(|r| regtypes.get(&r))
                                    .cloned()
                                {
                                    Some(t) => t,
                                    None => continue,
                                };
                                if let (Some(o), Some(sv)) =
                                    (obj, args[0].as_int().map(|v| v as i64))
                                {
                                    narrow_stores.push((o, sv));
                                }
                                if !ul_elem_ok(&at, ul_elem(ak))
                                    && !(is_narrow_ul(ak) && int_source_ok(&at))
                                {
                                    return None;
                                }
                                if let Some(oregs) = obj {
                                    if let Some(t) = reg_taint.get(&oregs).cloned() {
                                        for (i, bit) in t.iter().enumerate() {
                                            if *bit && i < mutates.len() {
                                                mutates[i] = true;
                                            }
                                        }
                                    }
                                }
                            }
                            "slice" => {
                                if args.len() != 2 {
                                    return None;
                                }
                                let mut ready = true;
                                for a in args {
                                    let t = match a
                                        .as_int()
                                        .map(|v| v as i64)
                                        .and_then(|r| regtypes.get(&r))
                                        .cloned()
                                    {
                                        Some(t) => t,
                                        None => {
                                            ready = false;
                                            break;
                                        }
                                    };
                                    if !int_reg_ok(&t) {
                                        return None;
                                    }
                                }
                                if !ready {
                                    continue;
                                }
                                let rt = RegType::Kind(ak);
                                let r = ii_opt(inst, "dst");
                                if reg_conflict(&regtypes, r, &rt) {
                                    return None;
                                }
                                if set_reg(&mut regtypes, r, rt) {
                                    changed = true;
                                }
                            }
                            _ => return None,
                        }
                    }
                    "range" => {
                        let mut ready = true;
                        for key in ["lo", "hi"] {
                            let t = match ii_opt(inst, key)
                                .and_then(|r| regtypes.get(&r))
                                .cloned()
                            {
                                Some(t) => t,
                                None => {
                                    ready = false;
                                    break;
                                }
                            };
                            if !int_reg_ok(&t) {
                                return None;
                            }
                        }
                        if !ready {
                            continue;
                        }
                        let rt = RegType::Kind("ul_i64");
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                        if let Some(rv) = r {
                            let lo_r = ii_opt(inst, "lo").and_then(|x| regrange.get(&x)).cloned();
                            let hi_r = ii_opt(inst, "hi").and_then(|x| regrange.get(&x)).cloned();
                            if let (Some(l), Some(h)) = (lo_r, hi_r) {
                                let incl = matches!(ig(inst, "incl"), Some(Json::Bool(true)));
                                let hi = if incl { h.1 } else { h.1 - 1 };
                                if range_join(&mut regrange, rv, (l.0, hi)) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    "fueltick" | "drop" | "dup" => {}
                    _ => return None,
                }
            }
            let new_prev: HashMap<String, (i128, i128)> = slotrange_cur
                .iter()
                .filter(|(sl, _)| !slot_poison.contains(*sl))
                .map(|(sl, rg)| (sl.clone(), *rg))
                .collect();
            let snap_changed = new_prev != slotrange_prev;
            slotrange_prev = new_prev;
            // Break only at a true fixpoint: if the snapshot grew
            // this pass, loads have not consumed it yet.
            if !changed && !snap_changed {
                break;
            }
        }
        // final validation
        let mut referenced_slots: HashSet<String> = param_slots.iter().cloned().collect();
        for (_bid, blk) in &fn_.blocks {
            for inst in &blk.insts {
                if let Some(Json::Str(s)) = ig(inst, "slot") {
                    referenced_slots.insert(s.clone());
                }
            }
        }
        for slot in &referenced_slots {
            if !slottypes.contains_key(slot) {
                return None;
            }
        }
        let kind_matches = |reg: Option<i64>, want: &str| -> bool {
            let t = match reg.and_then(|r| regtypes.get(&r)) {
                Some(x) => x,
                None => return false,
            };
            match t {
                RegType::Const(cv) => sc_unify_kind(want, cv).is_some(),
                RegType::Kind(k) => *k == want,
            }
        };
        for b in &reach_sorted {
            let blk = match fn_.block(*b) {
                Some(x) => x,
                None => return None,
            };
            for inst in &blk.insts {
                let op = match ig(inst, "op") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                match op {
                    "binop" => {
                        if ii_opt(inst, "a").and_then(|x| regtypes.get(&x)).is_none()
                            || ii_opt(inst, "b").and_then(|x| regtypes.get(&x)).is_none()
                        {
                            return None;
                        }
                    }
                    "call" => {
                        for av in crate::iarr(inst, "args") {
                            if av.as_int().map(|v| v as i64).and_then(|x| regtypes.get(&x)).is_none() {
                                return None;
                            }
                        }
                        let callee = match ig(inst, "callee") {
                            Some(Json::Str(s)) => s.as_str(),
                            _ => "",
                        };
                        let void_callee = callee == "std::print"
                            || self
                                .prog
                                .fns
                                .get(callee)
                                .map(|s| scalar_sig_type(&s.ret) == Some("void"))
                                .unwrap_or(false);
                        if !void_callee
                            && ii_opt(inst, "dst").and_then(|x| regtypes.get(&x)).is_none()
                        {
                            return None;
                        }
                    }
                    "load" => {
                        if ii_opt(inst, "dst").and_then(|x| regtypes.get(&x)).is_none() {
                            return None;
                        }
                    }
                    "store" => {
                        if ii_opt(inst, "src").and_then(|x| regtypes.get(&x)).is_none() {
                            return None;
                        }
                    }
                    _ => {}
                }
            }
            match term_kind(&blk.term) {
                "ret" => {
                    let v = term_get(&blk.term, "val").and_then(json_int);
                    if rk == "void" {
                        let ok = match v {
                            None => true,
                            Some(r) => matches!(
                                regtypes.get(&r),
                                Some(RegType::Const(Json::Null))
                            ),
                        };
                        if !ok {
                            return None;
                        }
                    } else if !kind_matches(v, rk) {
                        return None;
                    }
                }
                "branch" => {
                    let c = term_get(&blk.term, "cond").and_then(json_int);
                    if !kind_matches(c, "bool") {
                        return None;
                    }
                }
                _ => {}
            }
        }
        // Narrow-storage proof (bet 2): every recorded store into a
        // narrow list must be provably in-range (the emitter drops
        // the range check for proven stores; an unproven cast would
        // silently truncate). Slot-backed lists widen to ul_i64 via
        // the wrapper retry; reg-kind lists (params, temps) bail the
        // scalar path for this function.
        {
            let mut bad: Vec<String> = Vec::new();
            for (treg, src) in &narrow_stores {
                let (tk, slot_of): (Option<&'static str>, Option<String>) =
                    match regslot.get(treg) {
                        Some(sl) => (slottypes.get(sl).cloned(), Some(sl.clone())),
                        None => match regtypes.get(treg) {
                            Some(RegType::Kind(k)) if is_ul_kind(k) => (Some(*k), None),
                            _ => (None, None),
                        },
                    };
                let tk = match tk {
                    Some(k) if is_narrow_ul(k) => k,
                    _ => continue,
                };
                if store_proven(*src, ul_elem(tk), &regtypes, &regrange) {
                    continue;
                }
                match slot_of {
                    Some(sl) => {
                        if !bad.contains(&sl) {
                            bad.push(sl);
                        }
                    }
                    None => return None,
                }
            }
            if !bad.is_empty() {
                *invalid = bad;
                return None;
            }
        }
        // Void-returning fns enter the scalar path only when they
        // engage unboxed lists (UL param, or an annotation-seeded
        // UL local): automatic unboxing stays inside the documented
        // emit-C divergence, and plain scalar void helpers keep the
        // boxed ABI byte-identical to the Python emitter.
        if rk == "void" {
            let engages = pk.iter().any(|k| is_ul_kind(k))
                || seeded_slots
                    .iter()
                    .any(|s| slottypes.get(s).map(|k| is_ul_kind(k)).unwrap_or(false));
            if !engages {
                return None;
            }
        }
        Some(ScalarMeta {
            params: pk,
            ret: rk,
            regtypes,
            slottypes,
            mutates,
        })
    }

    /// Sound scalar bounds-check elision (see `scan_elision_block`).
    ///
    /// Recomputes, per indexget/indexset inst, whether its E150
    /// check is redundant: a dominating branch proved
    /// `idx_slot < len(arr_slot)` (guard dataflow, killed by any
    /// intervening store/call) and a must-analysis proves the idx
    /// slot is never negative. The RIR `elided` flag is ignored —
    /// checker proofs go stale when a slot is rebound between guard
    /// and index (see 04feb40), and `< len` alone does not prove
    /// `0 <= idx`. Returns (bid, inst_idx) positions allowed to
    /// skip the check.
    fn elided_insts(
        &self,
        fn_: &RirFn,
        reach: &HashSet<i64>,
        entry_bid: i64,
    ) -> (HashSet<(i64, usize)>, HashSet<(i64, usize)>) {
        let mut bids: Vec<i64> = reach.iter().cloned().collect();
        bids.sort();
        let mut succs: HashMap<i64, Vec<i64>> = HashMap::new();
        for bid in &bids {
            let blk = fn_.block(*bid).expect("reachable block");
            let mut ss: Vec<i64> = Vec::new();
            match term_kind(&blk.term) {
                "jump" => {
                    if let Some(to) = term_get(&blk.term, "to").and_then(json_int) {
                        ss.push(to);
                    }
                }
                "branch" => {
                    for k in ["then", "else"] {
                        if let Some(to) = term_get(&blk.term, k).and_then(json_int) {
                            ss.push(to);
                        }
                    }
                }
                _ => {}
            }
            ss.retain(|b| reach.contains(b));
            succs.insert(*bid, ss);
        }
        // blocks actually reachable from the analysis entry
        let mut entry_reach: HashSet<i64> = HashSet::new();
        let mut stack: Vec<i64> = vec![entry_bid];
        while let Some(b) = stack.pop() {
            if !entry_reach.insert(b) {
                continue;
            }
            if let Some(ss) = succs.get(&b) {
                for s in ss {
                    stack.push(*s);
                }
            }
        }
        let mut slot_universe: HashSet<String> = HashSet::new();
        for s in fn_.slots.iter().chain(fn_.param_slots.iter()) {
            slot_universe.insert(s.clone());
        }
        // fn-wide single-def maps (regs are defined once)
        let mut reg_slot: HashMap<i64, String> = HashMap::new();
        let mut reg_lenobj: HashMap<i64, i64> = HashMap::new();
        let mut reg_binop: HashMap<i64, (String, i64, i64)> = HashMap::new();
        let mut def_pos: HashMap<i64, (i64, i64)> = HashMap::new();
        let mut reg_const1: HashSet<i64> = HashSet::new();
        for bid in &bids {
            let blk = fn_.block(*bid).expect("reachable block");
            for (idx, inst) in blk.insts.iter().enumerate() {
                let op = match ig(inst, "op") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                if let Some(d) = ii_opt(inst, "dst") {
                    reg_slot.remove(&d);
                    reg_lenobj.remove(&d);
                    reg_binop.remove(&d);
                    def_pos.insert(d, (*bid, idx as i64));
                    match op {
                        "load" => {
                            if let Some(Json::Str(s)) = ig(inst, "slot") {
                                reg_slot.insert(d, s.clone());
                            }
                        }
                        "len" => {
                            if let Some(o) = ii_opt(inst, "obj") {
                                reg_lenobj.insert(d, o);
                            }
                        }
                        "method" => {
                            if matches!(ig(inst, "method"), Some(Json::Str(m)) if m.as_str() == "len")
                            {
                                if let Some(o) = ii_opt(inst, "obj") {
                                    reg_lenobj.insert(d, o);
                                }
                            }
                        }
                        "const" => {
                            if matches!(ig(inst, "val"), Some(Json::Int(v)) if *v == 1) {
                                reg_const1.insert(d);
                            }
                        }
                        "binop" => {
                            let bin = match ig(inst, "bin") {
                                Some(Json::Str(s)) => s.clone(),
                                _ => String::new(),
                            };
                            if let (Some(a), Some(b)) =
                                (ii_opt(inst, "a"), ii_opt(inst, "b"))
                            {
                                reg_binop.insert(d, (bin, a, b));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let empty_g: HashSet<(String, String)> = HashSet::new();
        let empty_s: HashSet<String> = HashSet::new();
        // nonneg must-analysis fixpoint (entry: nothing proven)
        let mut nn_entry: HashMap<i64, HashSet<String>> = HashMap::new();
        for bid in &bids {
            nn_entry.insert(
                *bid,
                if *bid == entry_bid {
                    HashSet::new()
                } else {
                    slot_universe.clone()
                },
            );
        }
        for _ in 0..10000 {
            let mut changed = false;
            let mut new_entry: HashMap<i64, HashSet<String>> = HashMap::new();
            for bid in &bids {
                let blk = fn_.block(*bid).expect("reachable block");
                let entry = nn_entry.get(bid).unwrap_or(&empty_s);
                let (_, _, exit_nn, _, _) = scan_elision_block(
                    blk,
                    *bid,
                    &empty_g,
                    entry,
                    &reg_slot,
                    &reg_lenobj,
                    &reg_binop,
                    &def_pos,
                    &reg_const1,
                    false,
                );
                if let Some(ss) = succs.get(bid) {
                    for s in ss {
                        match new_entry.get_mut(s) {
                            Some(e) => {
                                e.retain(|x| exit_nn.contains(x));
                            }
                            None => {
                                new_entry.insert(*s, exit_nn.clone());
                            }
                        }
                    }
                }
            }
            for bid in &bids {
                let ne = if *bid == entry_bid {
                    HashSet::new()
                } else {
                    new_entry
                        .get(bid)
                        .cloned()
                        .unwrap_or_else(|| nn_entry.get(bid).unwrap_or(&empty_s).clone())
                };
                if ne != *nn_entry.get(bid).unwrap_or(&empty_s) {
                    nn_entry.insert(*bid, ne);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // guard fixpoint (entry: no guards; then-edge gains the
        // branch cond's pending guard)
        let mut all_guards: HashSet<(String, String)> = HashSet::new();
        for a in &slot_universe {
            for i in &slot_universe {
                all_guards.insert((a.clone(), i.clone()));
            }
        }
        let mut g_entry: HashMap<i64, HashSet<(String, String)>> = HashMap::new();
        for bid in &bids {
            g_entry.insert(
                *bid,
                if *bid == entry_bid {
                    HashSet::new()
                } else {
                    all_guards.clone()
                },
            );
        }
        for _ in 0..10000 {
            let mut changed = false;
            let mut new_entry: HashMap<i64, HashSet<(String, String)>> = HashMap::new();
            for bid in &bids {
                let blk = fn_.block(*bid).expect("reachable block");
                let entry = g_entry.get(bid).unwrap_or(&empty_g);
                let (fall, pending, _, _, _) = scan_elision_block(
                    blk,
                    *bid,
                    entry,
                    &empty_s,
                    &reg_slot,
                    &reg_lenobj,
                    &reg_binop,
                    &def_pos,
                    &reg_const1,
                    false,
                );
                let mut edges: Vec<(i64, HashSet<(String, String)>)> = Vec::new();
                match term_kind(&blk.term) {
                    "jump" => {
                        if let Some(to) = term_get(&blk.term, "to").and_then(json_int) {
                            edges.push((to, fall.clone()));
                        }
                    }
                    "branch" => {
                        let mut then_set = fall.clone();
                        if let Some(c) = term_get(&blk.term, "cond").and_then(json_int) {
                            if let Some(g) = pending.get(&c) {
                                then_set.insert(g.clone());
                            }
                        }
                        if let Some(to) = term_get(&blk.term, "then").and_then(json_int) {
                            edges.push((to, then_set));
                        }
                        if let Some(to) = term_get(&blk.term, "else").and_then(json_int) {
                            edges.push((to, fall));
                        }
                    }
                    _ => {}
                }
                for (to, set) in edges {
                    if !reach.contains(&to) {
                        continue;
                    }
                    match new_entry.get_mut(&to) {
                        Some(e) => {
                            e.retain(|g| set.contains(g));
                        }
                        None => {
                            new_entry.insert(to, set);
                        }
                    }
                }
            }
            for bid in &bids {
                let ne = if *bid == entry_bid {
                    HashSet::new()
                } else {
                    new_entry
                        .get(bid)
                        .cloned()
                        .unwrap_or_else(|| g_entry.get(bid).unwrap_or(&empty_g).clone())
                };
                if ne != *g_entry.get(bid).unwrap_or(&empty_g) {
                    g_entry.insert(*bid, ne);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // final collect pass over entry-reachable blocks
        let mut out: HashSet<(i64, usize)> = HashSet::new();
        let mut incr_out: HashSet<(i64, usize)> = HashSet::new();
        for bid in &bids {
            if !entry_reach.contains(bid) {
                continue;
            }
            let blk = fn_.block(*bid).expect("reachable block");
            let ge = g_entry.get(bid).unwrap_or(&empty_g);
            let ne = nn_entry.get(bid).unwrap_or(&empty_s);
            let (_, _, _, positions, incrs) = scan_elision_block(
                blk,
                *bid,
                ge,
                ne,
                &reg_slot,
                &reg_lenobj,
                &reg_binop,
                &def_pos,
                &reg_const1,
                true,
            );
            for p in positions {
                out.insert((*bid, p));
            }
            for p in incrs {
                incr_out.insert((*bid, p));
            }
        }
        (out, incr_out)
    }

    /// Range-loop fusion candidates (see `ScalarEmitCtx::fused`):
    /// slots written exactly once from a `range` inst, whose loads
    /// feed only len/indexget, every such indexget is
    /// elision-approved, and the range def dominates all use
    /// blocks. Such loops iterate `lo + idx` directly instead of
    /// materializing the range list via `ul_range_i64`.
    fn fused_range_slots(
        &self,
        fn_: &RirFn,
        reach: &HashSet<i64>,
        entry_bid: i64,
        elided: &HashSet<(i64, usize)>,
    ) -> (HashMap<String, (i64, i64, bool)>, HashSet<i64>) {
        struct UseRec {
            role: String,
            bid: i64,
            idx: usize,
            op: String,
            method: String,
        }
        fn collect_uses(v: &Json, role: &str, out: &mut Vec<(i64, String)>) {
            match v {
                Json::Int(i) => out.push((*i as i64, role.to_string())),
                Json::Array(a) => {
                    for x in a {
                        collect_uses(x, role, out);
                    }
                }
                Json::Object(pairs) => {
                    for (k, v2) in pairs.iter() {
                        collect_uses(v2, k, out);
                    }
                }
                _ => {}
            }
        }
        let mut bids: Vec<i64> = reach.iter().cloned().collect();
        bids.sort();
        let mut preds: HashMap<i64, Vec<i64>> = HashMap::new();
        for bid in &bids {
            let blk = fn_.block(*bid).expect("reachable block");
            let mut ss: Vec<i64> = Vec::new();
            match term_kind(&blk.term) {
                "jump" => {
                    if let Some(to) = term_get(&blk.term, "to").and_then(json_int) {
                        ss.push(to);
                    }
                }
                "branch" => {
                    for k in ["then", "else"] {
                        if let Some(to) = term_get(&blk.term, k).and_then(json_int) {
                            ss.push(to);
                        }
                    }
                }
                _ => {}
            }
            ss.retain(|b| reach.contains(b));
            ss.sort();
            ss.dedup();
            for s in &ss {
                preds.entry(*s).or_default().push(*bid);
            }
        }
        // dominators (entry: itself only; others start optimistic)
        let all: HashSet<i64> = bids.iter().cloned().collect();
        let mut doms: HashMap<i64, HashSet<i64>> = HashMap::new();
        for b in &bids {
            if *b == entry_bid {
                let mut s1: HashSet<i64> = HashSet::new();
                s1.insert(*b);
                doms.insert(*b, s1);
            } else {
                doms.insert(*b, all.clone());
            }
        }
        for _ in 0..10000 {
            let mut changed = false;
            for b in &bids {
                if *b == entry_bid {
                    continue;
                }
                let ps = match preds.get(b) {
                    Some(p) if !p.is_empty() => p.clone(),
                    _ => continue,
                };
                let mut new: HashSet<i64> = all.clone();
                for p in &ps {
                    if let Some(dp) = doms.get(p) {
                        new = new.intersection(dp).cloned().collect();
                    }
                }
                new.insert(*b);
                let old = doms.get(b).unwrap_or(&all);
                if new != *old {
                    doms.insert(*b, new);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // inst scans: range defs, slot stores/loads, reg uses
        let mut range_defs: HashMap<i64, (i64, i64, bool, i64)> = HashMap::new();
        let mut stores: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        let mut loads: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        let mut uses: HashMap<i64, Vec<UseRec>> = HashMap::new();
        const USE_KEYS: [&str; 12] = [
            "arr", "obj", "src", "a", "b", "idx", "lo", "hi", "val", "args", "elems",
            "pairs",
        ];
        for bid in &bids {
            let blk = fn_.block(*bid).expect("reachable block");
            for (idx, inst) in blk.insts.iter().enumerate() {
                let op = match ig(inst, "op") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                let method = match ig(inst, "method") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                if op == "range" {
                    if let Some(d) = ii_opt(inst, "dst") {
                        if let (Some(lo), Some(hi)) =
                            (ii_opt(inst, "lo"), ii_opt(inst, "hi"))
                        {
                            let incl =
                                matches!(ig(inst, "incl"), Some(Json::Bool(true)));
                            range_defs.insert(d, (lo, hi, incl, *bid));
                        }
                    }
                } else if op == "store" {
                    if let (Some(Json::Str(sl)), Some(src)) =
                        (ig(inst, "slot"), ii_opt(inst, "src"))
                    {
                        stores.entry(sl.clone()).or_default().push((*bid, src));
                    }
                } else if op == "load" {
                    if let (Some(Json::Str(sl)), Some(d)) =
                        (ig(inst, "slot"), ii_opt(inst, "dst"))
                    {
                        loads.entry(sl.clone()).or_default().push((*bid, d));
                    }
                }
                // drop/dup are emission no-ops in the scalar path;
                // their reg mentions must not count as uses.
                if op != "const" && op != "drop" && op != "dup" {
                    if let Json::Object(pairs) = inst {
                        for (k, v) in pairs.iter() {
                            if USE_KEYS.contains(&k.as_str()) {
                                let mut found: Vec<(i64, String)> = Vec::new();
                                collect_uses(v, k, &mut found);
                                for (reg, role) in found {
                                    uses.entry(reg).or_default().push(UseRec {
                                        role,
                                        bid: *bid,
                                        idx,
                                        op: op.to_string(),
                                        method: method.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut fused: HashMap<String, (i64, i64, bool)> = HashMap::new();
        let mut fused_regs: HashSet<i64> = HashSet::new();
        for (slot, sts) in stores.iter() {
            if sts.len() != 1 || fn_.param_slots.contains(slot) {
                continue;
            }
            let (store_bid, src_reg) = sts[0];
            let &(lo, hi, incl, def_bid) = match range_defs.get(&src_reg) {
                Some(x) => x,
                None => continue,
            };
            if def_bid != store_bid {
                continue;
            }
            // the range reg is used exactly once: by that store
            match uses.get(&src_reg) {
                Some(u) if u.len() == 1 && u[0].role == "src" && u[0].bid == store_bid => {}
                _ => continue,
            }
            let mut ok = true;
            let mut indexgets: Vec<(i64, usize)> = Vec::new();
            let mut use_bids: Vec<i64> = Vec::new();
            if let Some(lds) = loads.get(slot) {
                for (_lbid, dst) in lds {
                    if let Some(us) = uses.get(dst) {
                        for u in us {
                            if u.role == "obj"
                                && (u.op == "len"
                                    || (u.op == "method" && u.method == "len"))
                            {
                                use_bids.push(u.bid);
                            } else if u.role == "arr" && u.op == "indexget" {
                                indexgets.push((u.bid, u.idx));
                                use_bids.push(u.bid);
                            } else {
                                ok = false;
                            }
                        }
                    }
                }
            }
            if !ok {
                continue;
            }
            if indexgets.iter().any(|p| !elided.contains(p)) {
                continue;
            }
            // the range def dominates every use block (bound regs
            // are assigned there and SSA-live afterwards)
            if use_bids
                .iter()
                .any(|b| !doms.get(b).map(|d| d.contains(&def_bid)).unwrap_or(false))
            {
                continue;
            }
            fused.insert(slot.clone(), (lo, hi, incl));
            fused_regs.insert(src_reg);
        }
        (fused, fused_regs)
    }

    pub fn scalar_impl(&self, qname: &str, fn_: &RirFn, meta: &ScalarMeta) -> String {
        let sym = c_str(qname);
        let regtypes = &meta.regtypes;
        let slottypes = &meta.slottypes;
        let pk = &meta.params;
        let rk = meta.ret;
        let cparams = if pk.is_empty() {
            "void".to_string()
        } else {
            pk.iter()
                .enumerate()
                .map(|(i, k)| format!("{} a{}", scalar_ctype(k), i))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut lines: Vec<String> = vec![format!(
            "static {} {}_s({}) {{",
            scalar_ctype(rk),
            sy(qname),
            cparams
        )];
        let meter_off = self.meter_off(qname);
        if !meter_off {
            lines.push(format!(
                "    if (++call_depth > 1000) trap_now(\"E163\", \"call depth exceeded (possible unbounded recursion)\", {});",
                sym
            ));
        }
        let mut slot_names: Vec<&String> = slottypes.keys().collect();
        slot_names.sort();
        for slot in &slot_names {
            let k = slottypes[*slot];
            lines.push(format!(
                "    {} slot_{} = {};",
                scalar_ctype(k),
                crate::sanitize(slot),
                sc_zero(k)
            ));
        }
        for (i, slot) in fn_.param_slots.iter().enumerate() {
            lines.push(format!("    slot_{} = a{};", crate::sanitize(slot), i));
        }
        let mut regs: Vec<i64> = regtypes.keys().cloned().collect();
        regs.sort();
        for r in &regs {
            let kind: &'static str = match &regtypes[r] {
                RegType::Const(cv) => sc_const_kind(cv).unwrap_or("i64"),
                RegType::Kind(k) => k,
            };
            if kind == "void" {
                // Null returnValue register of a void fn: carries no
                // C value (constant-null regtype only).
                continue;
            }
            lines.push(format!(
                "    {} v{} = {};",
                scalar_ctype(kind),
                r,
                sc_zero(kind)
            ));
        }
        let reach = reachable_blocks(fn_);
        let mut reach_sorted: Vec<i64> = reach.iter().cloned().collect();
        reach_sorted.sort();
        let entry_bid = reach_sorted.first().cloned().unwrap_or(0);
        let data_entry = if reach.contains(&fn_.entry) {
            fn_.entry
        } else {
            entry_bid
        };
        let (elided, incr_safe) = self.elided_insts(fn_, &reach, data_entry);
        let mut reg_slot: HashMap<i64, String> = HashMap::new();
        for bid in &reach_sorted {
            let blk0 = fn_.block(*bid).expect("reachable block");
            for inst in &blk0.insts {
                if matches!(ig(inst, "op"), Some(Json::Str(o)) if o.as_str() == "load") {
                    if let (Some(d), Some(Json::Str(sl))) =
                        (ii_opt(inst, "dst"), ig(inst, "slot"))
                    {
                        reg_slot.insert(d, sl.clone());
                    }
                }
            }
        }
        let (fused, fused_range_regs) =
            self.fused_range_slots(fn_, &reach, data_entry, &elided);
        let ctx = ScalarEmitCtx {
            elided: &elided,
            incr_safe: &incr_safe,
            fused: &fused,
            fused_range_regs: &fused_range_regs,
            reg_slot: &reg_slot,
        };
        let dec = if meter_off { "" } else { "call_depth--; " };
        for bid in &reach_sorted {
            let blk = fn_.block(*bid).expect("reachable block");
            lines.push(format!("  L{}:;", bid));
            let insts = &blk.insts;
            // tail-call optimization
            let mut tail_idx: Option<usize> = None;
            if self.release || self.total_fns.contains(qname) {
                if term_kind(&blk.term) == "ret" && term_get(&blk.term, "val").is_some() {
                    let tval = term_get(&blk.term, "val").and_then(json_int);
                    for idx in (0..insts.len()).rev() {
                        let inst = &insts[idx];
                        let iop = match ig(inst, "op") {
                            Some(Json::Str(s)) => s.as_str(),
                            _ => "",
                        };
                        if ["drop", "dup", "fueltick"].contains(&iop) {
                            continue;
                        }
                        if iop == "call"
                            && matches!(ig(inst, "callee"), Some(Json::Str(c)) if c == qname)
                            && ii_opt(inst, "dst") == tval
                        {
                            tail_idx = Some(idx);
                        }
                        break;
                    }
                }
            }
            for (idx, inst) in insts.iter().enumerate() {
                if Some(idx) == tail_idx {
                    for (ai, av) in crate::iarr(inst, "args").iter().enumerate() {
                        let a = av.as_int().map(|v| v as i64).unwrap_or(0);
                        lines.push(format!(
                            "    {} __ta{} = ({})v{};",
                            scalar_ctype(pk[ai]),
                            ai,
                            scalar_ctype(pk[ai]),
                            a
                        ));
                    }
                    for (ai, slot) in fn_.param_slots.iter().enumerate() {
                        lines.push(format!("    slot_{} = __ta{};", crate::sanitize(slot), ai));
                    }
                    lines.push(format!("    goto L{};", entry_bid));
                    break;
                }
                lines.extend(self.scalar_inst(qname, inst, meta, &ctx, *bid, idx));
            }
            if tail_idx.is_some() {
                continue;
            }
            match term_kind(&blk.term) {
                "ret" => {
                    if rk == "void" {
                        lines.push(format!("    {}return;", dec));
                    } else {
                        let v = term_get(&blk.term, "val").and_then(json_int);
                        let ret = match v {
                            Some(v) => format!("({})v{}", scalar_ctype(rk), v),
                            None => sc_zero(rk).to_string(),
                        };
                        lines.push(format!("    {}return {};", dec, ret));
                    }
                }
                "jump" => {
                    let to = term_get(&blk.term, "to").and_then(json_int).unwrap_or(0);
                    lines.push(format!("    goto L{};", to));
                }
                "branch" => {
                    let cond = term_get(&blk.term, "cond").and_then(json_int).unwrap_or(0);
                    let then = term_get(&blk.term, "then").and_then(json_int).unwrap_or(0);
                    let els = term_get(&blk.term, "else").and_then(json_int).unwrap_or(0);
                    lines.push(format!(
                        "    if (v{}) goto L{}; else goto L{};",
                        cond, then, els
                    ));
                }
                _ => {}
            }
        }
        if rk == "void" {
            lines.push(format!("    {}return;", dec));
        } else {
            lines.push(format!("    {}return {};", dec, sc_zero(rk)));
        }
        lines.push("}".to_string());
        lines.join("\n")
    }

    pub fn scalar_inst(
        &self,
        qname: &str,
        inst: &Json,
        meta: &ScalarMeta,
        ctx: &ScalarEmitCtx,
        bid: i64,
        idx: usize,
    ) -> Vec<String> {
        let elide = ctx.elided.contains(&(bid, idx));
        let sym = c_str(qname);
        let regtypes = &meta.regtypes;
        let slottypes = &meta.slottypes;
        let op = match ig(inst, "op") {
            Some(Json::Str(s)) => s.as_str(),
            _ => "",
        };
        let dst = ii_opt(inst, "dst").unwrap_or(0);
        let mut l: Vec<String> = Vec::new();
        match op {
            "fueltick" => {
                if !self.meter_off(qname) {
                    let cost = ii_opt(inst, "cost").unwrap_or(1);
                    l.push(format!("    charge_fuel({}, {});", cost, sym));
                }
            }
            "const" => {
                let v = ig(inst, "val").cloned().unwrap_or(Json::Null);
                if matches!(v, Json::Null) {
                    // Null const: only materializes as a void fn's
                    // returnValue (no C declaration); nothing to emit.
                    return l;
                }
                l.push(format!("    v{} = {};", dst, sc_literal(&v)));
            }
            "load" => {
                let slot = match ig(inst, "slot") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!("    v{} = slot_{};", dst, crate::sanitize(slot)));
            }
            "store" => {
                let slot = match ig(inst, "slot") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let sk = slottypes[&slot];
                let src = ii(inst, "src");
                l.push(format!(
                    "    slot_{} = ({})v{};",
                    crate::sanitize(&slot),
                    scalar_ctype(sk),
                    src
                ));
            }
            "binop" => {
                let bop = match ig(inst, "bin") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let a = ii(inst, "a");
                let b = ii(inst, "b");
                if bop == "and" || bop == "or" {
                    let cop = if bop == "and" { "&&" } else { "||" };
                    l.push(format!("    v{} = (v{} {} v{});", dst, a, cop, b));
                    return l;
                }
                let common = sc_promote(
                    sc_unify(&regtypes[&a], &regtypes[&b]).expect("scalar binop kinds unify"),
                );
                let ct = scalar_ctype(common);
                let va = format!("({})v{}", ct, a);
                let vb = format!("({})v{}", ct, b);
                if CMP_OPS.contains(&bop.as_str()) || common == "f64" {
                    l.push(format!("    v{} = ({} {} {});", dst, va, bop, vb));
                } else if ["+", "-", "*"].contains(&bop.as_str()) {
                    if self.proven.contains(qname) || ctx.incr_safe.contains(&(bid, idx)) {
                        l.push(format!("    v{} = ({} {} {});", dst, va, bop, vb));
                    } else {
                        let fnname = match bop.as_str() {
                            "+" => "add",
                            "-" => "sub",
                            _ => "mul",
                        };
                        l.push(format!(
                            "    {{ {} __r; if (__builtin_{}_overflow({}, {}, &__r)) trap_now(\"E152\", \"integer overflow\", {}); v{} = __r; }}",
                            ct, fnname, va, vb, sym, dst
                        ));
                    }
                } else if bop == "/" || bop == "%" {
                    if !self.proven.contains(qname) {
                        l.push(format!(
                            "    if ({} == 0) trap_now(\"E152\", \"division by zero\", {});",
                            vb, sym
                        ));
                        if common == "i64" {
                            l.push(format!(
                                "    if ({} == INT64_MIN && {} == -1) trap_now(\"E152\", \"integer overflow\", {});",
                                va, vb, sym
                            ));
                        }
                    }
                    l.push(format!("    v{} = ({} {} {});", dst, va, bop, vb));
                }
            }
            "unop" => {
                let a = ii(inst, "a");
                let ta = &regtypes[&a];
                let k: &'static str = match ta {
                    RegType::Kind(k) => *k,
                    RegType::Const(cv) => sc_const_kind(cv).unwrap_or("i64"),
                };
                let un = match ig(inst, "un") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                if un == "!" {
                    l.push(format!("    v{} = !v{};", dst, a));
                } else if k == "i64" {
                    if !self.proven.contains(qname) {
                        l.push(format!(
                            "    if (v{} == INT64_MIN) trap_now(\"E152\", \"integer overflow\", {});",
                            a, sym
                        ));
                    }
                    l.push(format!("    v{} = -v{};", dst, a));
                } else {
                    l.push(format!("    v{} = -v{};", dst, a));
                }
            }
            "call" => {
                let callee = match ig(inst, "callee") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                if callee == "std::print" {
                    let args = crate::iarr(inst, "args");
                    if let Some(av) = args.first() {
                        let ar = av.as_int().map(|v| v as i64).unwrap_or(0);
                        let ak = match regtypes.get(&ar) {
                            Some(RegType::Kind(k)) => *k,
                            Some(RegType::Const(cv)) => sc_const_kind(cv).unwrap_or("i64"),
                            None => "i64",
                        };
                        l.push(format!("    call_print({});", sc_box(&format!("v{}", ar), ak)));
                    }
                    return l;
                }
                let csig = self
                    .prog
                    .fns
                    .get(&callee)
                    .expect("scalar call callee signature");
                let cpk: Vec<&'static str> = csig
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| param_sig_kind(&csig, i, p).expect("scalar callee param kind"))
                    .collect();
                let args: Vec<String> = crate::iarr(inst, "args")
                    .iter()
                    .zip(cpk.iter())
                    .map(|(av, k)| {
                        let r = av.as_int().map(|v| v as i64).unwrap_or(0);
                        let ak = match regtypes.get(&r) {
                            Some(RegType::Kind(kk)) => Some(*kk),
                            _ => None,
                        };
                        match ak {
                            // Narrow arg -> wide param: widen a copy
                            // (callers reaching here proved the callee
                            // does not mutate this param).
                            Some(ak) if ak != *k && is_narrow_ul(ak) && *k == "ul_i64" => {
                                format!("ul_widen_{}(v{})", ul_elem(ak), r)
                            }
                            _ => format!("({})v{}", scalar_ctype(k), r),
                        }
                    })
                    .collect();
                if scalar_sig_type(&csig.ret) == Some("void") {
                    l.push(format!("    {}_s({});", sy(&callee), args.join(", ")));
                } else {
                    l.push(format!("    v{} = {}_s({});", dst, sy(&callee), args.join(", ")));
                }
            }
            "alloc" => {
                if let Some(RegType::Kind(k)) = regtypes.get(&dst) {
                    if is_ul_kind(k) {
                        l.push(format!("    v{} = ul_new_{}(0);", dst, ul_elem(k)));
                    }
                }
            }
            "listlit" => {
                let ak = match regtypes.get(&dst) {
                    Some(RegType::Kind(k)) => *k,
                    _ => "ul_i64",
                };
                let ek = ul_elem(ak);
                let elems = crate::iarr(inst, "elems");
                l.push(format!("    v{} = ul_new_{}({});", dst, ek, elems.len()));
                for (j, e) in elems.iter().enumerate() {
                    let er = e.as_int().map(|v| v as i64).unwrap_or(0);
                    l.push(format!(
                        "    v{}->elems[{}] = ({})v{};",
                        dst,
                        j,
                        scalar_ctype(ek),
                        er
                    ));
                }
            }
            "indexget" => {
                // Bounds-check unless `elided_insts` proved it
                // redundant from a dominating guard. The RIR
                // `elided` flag is never trusted: checker proofs go
                // stale when a slot is rebound (slice) between guard
                // and index, which would read out of bounds.
                let arr = ii(inst, "arr");
                let idx = ii(inst, "idx");
                let fused_lo = ctx
                    .reg_slot
                    .get(&arr)
                    .and_then(|sl| ctx.fused.get(sl))
                    .map(|f| f.0);
                if let Some(lo) = fused_lo {
                    // Fused range loop: the element is lo + idx
                    // (fusion requires this indexget elision-approved).
                    l.push(format!(
                        "    v{} = (int64_t)v{} + (int64_t)v{};",
                        dst, lo, idx
                    ));
                } else {
                    if !elide {
                        l.push(format!(
                            "    {{ long long __i = (long long)v{}; if (__i < 0 || __i >= (long long)v{}->len) {{ char m[128]; snprintf(m, sizeof(m), \"index out of bounds: %lld (len %lld)\", __i, (long long)v{}->len); trap_now(\"E150\", m, {}); }} }}",
                            idx, arr, arr, sym
                        ));
                    }
                    l.push(format!(
                        "    v{} = v{}->elems[(uint64_t)v{}];",
                        dst, arr, idx
                    ));
                }
            }
            "indexset" => {
                let arr = ii(inst, "arr");
                let idx = ii(inst, "idx");
                let val = ii(inst, "val");
                let ak = match regtypes.get(&arr) {
                    Some(RegType::Kind(k)) => *k,
                    _ => "ul_i64",
                };
                if !elide {
                    l.push(format!(
                        "    {{ long long __i = (long long)v{}; if (__i < 0 || __i >= (long long)v{}->len) {{ char m[128]; snprintf(m, sizeof(m), \"index out of bounds: %lld (len %lld)\", __i, (long long)v{}->len); trap_now(\"E150\", m, {}); }} }}",
                        idx, arr, arr, sym
                    ));
                }
                l.push(format!(
                    "    v{}->elems[(uint64_t)v{}] = ({})v{};",
                    arr,
                    idx,
                    scalar_ctype(ul_elem(ak)),
                    val
                ));
            }
            "len" => {
                let obj = ii(inst, "obj");
                let fused = ctx
                    .reg_slot
                    .get(&obj)
                    .and_then(|sl| ctx.fused.get(sl))
                    .cloned();
                match fused {
                    Some((lo, hi, incl)) => push_virtual_len(&mut l, dst, lo, hi, incl),
                    None => {
                        l.push(format!("    v{} = (int64_t)v{}->len;", dst, obj));
                    }
                }
            }
            "method" => {
                let obj = ii(inst, "obj");
                let mname = match ig(inst, "method") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let ak = match regtypes.get(&obj) {
                    Some(RegType::Kind(k)) => *k,
                    _ => "ul_i64",
                };
                let ek = ul_elem(ak);
                let args: Vec<i64> = crate::iarr(inst, "args")
                    .iter()
                    .map(|av| av.as_int().map(|v| v as i64).unwrap_or(0))
                    .collect();
                match mname.as_str() {
                    "len" => {
                        let fused = ctx
                            .reg_slot
                            .get(&obj)
                            .and_then(|sl| ctx.fused.get(sl))
                            .cloned();
                        match fused {
                            Some((lo, hi, incl)) => {
                                push_virtual_len(&mut l, dst, lo, hi, incl)
                            }
                            None => {
                                l.push(format!("    v{} = (int64_t)v{}->len;", dst, obj));
                            }
                        }
                    }
                    "push" => {
                        if !args.is_empty() {
                            l.push(format!(
                                "    ul_push_{}(v{}, ({})v{});",
                                ek,
                                obj,
                                scalar_ctype(ek),
                                args[0]
                            ));
                        }
                    }
                    "slice" => {
                        if args.len() == 2 {
                            l.push(format!(
                                "    v{} = ul_slice_{}(v{}, (int64_t)v{}, (int64_t)v{});",
                                dst, ek, obj, args[0], args[1]
                            ));
                        }
                    }
                    _ => {}
                }
            }
            "range" => {
                let lo = ii(inst, "lo");
                let hi = ii(inst, "hi");
                let incl = matches!(ig(inst, "incl"), Some(Json::Bool(true)));
                if !ctx.fused_range_regs.contains(&dst) {
                    l.push(format!(
                        "    v{} = ul_range_i64((int64_t)v{}, (int64_t)v{}, {});",
                        dst,
                        lo,
                        hi,
                        if incl { 1 } else { 0 }
                    ));
                }
            }
            _ => {}
        }
        l
    }

    pub fn scalar_adapter(&self, qname: &str, _fn: &RirFn, meta: &ScalarMeta) -> String {
        let sym = c_str(qname);
        let pk = &meta.params;
        let rk = meta.ret;
        let params: Vec<String> = (0..pk.len()).map(|i| format!("Val *a{}", i)).collect();
        let mut lines: Vec<String> =
            vec![format!("static Val *{}_impl({}) {{", sy(qname), params.join(", "))];
        let mut args: Vec<String> = Vec::new();
        for (i, k) in pk.iter().enumerate() {
            if is_ul_kind(k) {
                lines.push(format!(
                    "    {} __u{} = {};",
                    scalar_ctype(k),
                    i,
                    sc_unbox(&format!("a{}", i), k, &sym)
                ));
                args.push(format!("__u{}", i));
            } else {
                args.push(sc_unbox(&format!("a{}", i), k, &sym));
            }
        }
        if rk == "void" {
            lines.push(format!("    {}_s({});", sy(qname), args.join(", ")));
        } else {
            lines.push(format!(
                "    {} __r = {}_s({});",
                scalar_ctype(rk),
                sy(qname),
                args.join(", ")
            ));
        }
        // Copy-back for mutated ul params: the caller's boxed list
        // observes pushes/indexsets made inside the scalar callee.
        // (Two aliased ul params to one call: last copy-back wins.)
        for (i, k) in pk.iter().enumerate() {
            if is_ul_kind(k) && meta.mutates.get(i).cloned().unwrap_or(false) {
                lines.push(format!(
                    "    ul_writeback_{}(a{}, __u{});",
                    ul_elem(k),
                    i,
                    i
                ));
            }
        }
        if rk == "void" {
            lines.push("    return mk_none();".to_string());
        } else {
            lines.push(format!("    return {};", sc_box("__r", rk)));
        }
        lines.push("}".to_string());
        lines.join("\n")
    }
}
