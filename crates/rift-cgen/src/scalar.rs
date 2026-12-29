//! Scalar fast-path: `_SCALAR_CTYPE`, `_reachable_blocks`,
//! `_scalar_sig_type`, `_sc_*` helpers, `_compute_scalar`,
//! `_scalar_check`, `_scalar_impl`, `_scalar_inst`,
//! `_scalar_adapter` — direct port of cgen.py's scalar section.

use std::collections::{HashMap, HashSet};

use rift_core::json::{py_float_repr, Json};
use rift_core::types::Ty;
use rift_rir::RirFn;

use crate::{c_str, ig, ii, ii_opt, term_get, term_kind, CGen};
use crate::sy;

pub fn scalar_ctype(kind: &str) -> &'static str {
    match kind {
        "i64" => "int64_t",
        "u64" => "uint64_t",
        "f64" => "double",
        "bool" => "int",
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
        _ => None,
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
        _ => None,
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
                None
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
pub fn sc_unbox(v: &str, kind: &str) -> String {
    match kind {
        "i64" => format!("(int64_t){}->i", v),
        "u64" => format!("(uint64_t){}->i", v),
        "f64" => format!("({}->tag == T_FLOAT ? {}->f : (double){}->i)", v, v, v),
        _ => format!("({}->i != 0)", v),
    }
}

/// `_sc_box`
pub fn sc_box(v: &str, kind: &str) -> String {
    match kind {
        "i64" => format!("mk_int((int64_t)({}))", v),
        "u64" => format!("mk_int((int64_t)(uint64_t)({}))", v),
        "f64" => format!("mk_float((double)({}))", v),
        _ => format!("mk_bool({})", v),
    }
}

/// `_sc_zero`
pub fn sc_zero(kind: &str) -> &'static str {
    if kind == "f64" {
        "0.0"
    } else {
        "0"
    }
}

pub struct ScalarMeta {
    pub params: Vec<&'static str>,
    pub ret: &'static str,
    pub regtypes: HashMap<i64, RegType>,
    pub slottypes: HashMap<String, &'static str>,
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
            if sig.params.iter().any(|p| scalar_sig_type(&p.1).is_none()) {
                continue;
            }
            eligible.insert(qname.clone());
        }
        let mut metas: HashMap<String, ScalarMeta> = HashMap::new();
        loop {
            let mut changed = false;
            let mut order: Vec<String> = eligible.iter().cloned().collect();
            order.sort();
            for qname in order {
                if !eligible.contains(&qname) {
                    continue;
                }
                match self.scalar_check(&qname, &eligible) {
                    None => {
                        eligible.remove(&qname);
                        metas.remove(&qname);
                        changed = true;
                    }
                    Some(meta) => {
                        metas.insert(qname, meta);
                    }
                }
            }
            if !changed {
                break;
            }
        }
        self.scalar = metas;
    }

    fn scalar_check(&self, qname: &str, eligible: &HashSet<String>) -> Option<ScalarMeta> {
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
        for p in &sig.params {
            pk.push(scalar_sig_type(&p.1)?);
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
        let mut regtypes: HashMap<i64, RegType> = HashMap::new();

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
                            _ => return None,
                        };
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &t) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, t) {
                            changed = true;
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
                        if reg_conflict(&regtypes, r, &t) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, t) {
                            changed = true;
                        }
                    }
                    "store" => {
                        let src = ii_opt(inst, "src");
                        let st = match src.and_then(|s| regtypes.get(&s)) {
                            Some(x) => x.clone(),
                            None => continue,
                        };
                        let slot = match ig(inst, "slot") {
                            Some(Json::Str(s)) => s.clone(),
                            _ => String::new(),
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
                                        return None;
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
                                Some(k) if ["i64", "u64", "f64"].contains(&k) => k,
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
                            if k != "i64" && k != "f64" {
                                return None;
                            }
                            k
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
                        if !eligible.contains(&callee) || propagate || presult {
                            return None;
                        }
                        let csig = match self.prog.fns.get(&callee) {
                            Some(x) => x,
                            None => return None,
                        };
                        let mut cpk: Vec<&'static str> = Vec::new();
                        for p in &csig.params {
                            match scalar_sig_type(&p.1) {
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
                        for (av, want) in args.iter().zip(cpk.iter()) {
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
                                        return None;
                                    }
                                }
                            }
                        }
                        if !ready {
                            continue;
                        }
                        let rt = RegType::Kind(crk);
                        let r = ii_opt(inst, "dst");
                        if reg_conflict(&regtypes, r, &rt) {
                            return None;
                        }
                        if set_reg(&mut regtypes, r, rt) {
                            changed = true;
                        }
                    }
                    "fueltick" | "drop" | "dup" => {}
                    _ => return None,
                }
            }
            if !changed {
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
                        if ii_opt(inst, "dst").and_then(|x| regtypes.get(&x)).is_none() {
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
                    if !kind_matches(v, rk) {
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
        Some(ScalarMeta {
            params: pk,
            ret: rk,
            regtypes,
            slottypes,
        })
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
                lines.extend(self.scalar_inst(qname, inst, meta));
            }
            if tail_idx.is_some() {
                continue;
            }
            match term_kind(&blk.term) {
                "ret" => {
                    let v = term_get(&blk.term, "val").and_then(json_int);
                    let ret = match v {
                        Some(v) => format!("({})v{}", scalar_ctype(rk), v),
                        None => sc_zero(rk).to_string(),
                    };
                    lines.push(format!("    {}return {};", dec, ret));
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
        lines.push(format!("    {}return {};", dec, sc_zero(rk)));
        lines.push("}".to_string());
        lines.join("\n")
    }

    pub fn scalar_inst(&self, qname: &str, inst: &Json, meta: &ScalarMeta) -> Vec<String> {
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
                let common = sc_unify(&regtypes[&a], &regtypes[&b])
                    .expect("scalar binop kinds unify");
                let ct = scalar_ctype(common);
                let va = format!("({})v{}", ct, a);
                let vb = format!("({})v{}", ct, b);
                if CMP_OPS.contains(&bop.as_str()) || common == "f64" {
                    l.push(format!("    v{} = ({} {} {});", dst, va, bop, vb));
                } else if ["+", "-", "*"].contains(&bop.as_str()) {
                    if self.proven.contains(qname) {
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
                let csig = self
                    .prog
                    .fns
                    .get(&callee)
                    .expect("scalar call callee signature");
                let cpk: Vec<&'static str> = csig
                    .params
                    .iter()
                    .map(|p| scalar_sig_type(&p.1).expect("scalar callee param kind"))
                    .collect();
                let args: Vec<String> = crate::iarr(inst, "args")
                    .iter()
                    .zip(cpk.iter())
                    .map(|(av, k)| format!("({})v{}", scalar_ctype(k), av.as_int().map(|v| v as i64).unwrap_or(0)))
                    .collect();
                l.push(format!("    v{} = {}_s({});", dst, sy(&callee), args.join(", ")));
            }
            _ => {}
        }
        l
    }

    pub fn scalar_adapter(&self, qname: &str, _fn: &RirFn, meta: &ScalarMeta) -> String {
        let pk = &meta.params;
        let rk = meta.ret;
        let params: Vec<String> = (0..pk.len()).map(|i| format!("Val *a{}", i)).collect();
        let args: Vec<String> = pk
            .iter()
            .enumerate()
            .map(|(i, k)| sc_unbox(&format!("a{}", i), k))
            .collect();
        [
            format!("static Val *{}_impl({}) {{", sy(qname), params.join(", ")),
            format!(
                "    {} __r = {}_s({});",
                scalar_ctype(rk),
                sy(qname),
                args.join(", ")
            ),
            format!("    return {};", sc_box("__r", rk)),
            "}".to_string(),
        ]
        .join("\n")
    }
}
