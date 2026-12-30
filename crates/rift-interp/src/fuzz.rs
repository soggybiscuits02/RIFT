//! Tier-1 verification — transcription of `src/rift/fuzz.py`:
//! signature-driven generators (same `random.Random` call sequence
//! as the oracle), req filtering, greedy delta-shrinking, and the
//! bounded DFS over cooperative-scheduler interleavings for
//! `verify` blocks.

use rift_core::ast::FnDef;
use rift_core::json::Json;
use rift_core::types::{Prog, Ty};

use crate::contracts::eval_contract;
use crate::machine::Machine;
use crate::rng::PyRandom;
use crate::trap::RiftTrap;
use crate::val::{fmt_value, py_str, Value};

pub(crate) fn bounds(ty: &Ty) -> (i128, i128) {
    match ty {
        Ty::Refined(base, (lo, hi), _, _) if matches!(**base, Ty::Int(..)) => (*lo, *hi),
        Ty::Int(signed, bits) => {
            let bits = *bits as u32;
            if *signed {
                if bits >= 128 {
                    (i128::MIN, i128::MAX)
                } else {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                }
            } else if bits >= 127 {
                (0, i128::MAX)
            } else {
                (0, (1i128 << bits) - 1)
            }
        }
        _ => (0, 1000),
    }
}

fn round_py(v: f64, ndigits: i32) -> f64 {
    // Python round(x, n): correctly-rounded decimal rounding.
    // Rust's float Display with precision is exact (round-half-even
    // on the true binary value), matching CPython's dtoa path.
    let s = format!("{:.*}", ndigits as usize, v);
    s.parse::<f64>().unwrap_or(v)
}

pub fn gen_value(ty: &Ty, rng: &mut PyRandom, prog: &Prog, depth: usize) -> Value {
    match ty {
        Ty::Any | Ty::Var(_) => Value::Int(rng.randint(0, 100)),
        Ty::Refined(base, (lo, hi), min_len, _) => match &**base {
            Ty::Int(..) => Value::Int(rng.randint(*lo, *hi)),
            Ty::Str => {
                let n = (*min_len).max(1);
                let count = n + rng.randint(0, 3);
                let alpha = b"abcdefghijklmnopqrstuvwxyz";
                let mut s = String::new();
                for _ in 0..count {
                    s.push(alpha[rng.choice_index(26)] as char);
                }
                Value::Str(s)
            }
            _ => gen_value(base, rng, prog, depth),
        },
        Ty::Int(..) => {
            let (lo, hi) = bounds(ty);
            let hi_c = hi.min(lo + 10_000);
            let choice = rng.random();
            if choice < 0.15 {
                Value::Int(lo)
            } else if choice < 0.3 {
                Value::Int(hi_c)
            } else if choice < 0.4 {
                Value::Int(if lo + 1 <= hi_c { lo + 1 } else { lo })
            } else {
                Value::Int(rng.randint(lo, hi_c))
            }
        }
        Ty::Float(_) => Value::Float(round_py(rng.uniform(-100.0, 100.0), 3)),
        Ty::Bool => Value::Bool(rng.random() < 0.5),
        Ty::Str => {
            let n = rng.randint(0, 8);
            let alpha = "abcdefghijklmnopqrstuvwxyz012";
            let alpha_c: Vec<char> = alpha.chars().collect();
            let mut s = String::new();
            for _ in 0..n {
                s.push(alpha_c[rng.choice_index(alpha_c.len())]);
            }
            Value::Str(s)
        }
        Ty::Bytes => {
            let n = rng.randint(0, 8);
            let mut b = Vec::new();
            for _ in 0..n {
                b.push(rng.randint(0, 255) as u8);
            }
            Value::Bytes(b)
        }
        Ty::List(inner) => {
            if depth > 2 {
                return Value::list_new(Vec::new());
            }
            let n = rng.randint(0, 5);
            let mut out = Vec::new();
            for _ in 0..n {
                out.push(gen_value(inner, rng, prog, depth + 1));
            }
            Value::list_new(out)
        }
        Ty::Dict(kt, vt) => {
            if depth > 2 {
                return Value::Dict(std::rc::Rc::new(std::cell::RefCell::new(Vec::new())));
            }
            let n = rng.randint(0, 3);
            let mut pairs: Vec<(Value, Value)> = Vec::new();
            for _ in 0..n {
                let k = gen_value(kt, rng, prog, depth + 1);
                let v = gen_value(vt, rng, prog, depth + 1);
                if !pairs.iter().any(|(ek, _)| crate::val::py_eq(ek, &k)) {
                    pairs.push((k, v));
                }
            }
            Value::Dict(std::rc::Rc::new(std::cell::RefCell::new(pairs)))
        }
        Ty::Set(et) => {
            if depth > 2 {
                return Value::Dict(std::rc::Rc::new(std::cell::RefCell::new(Vec::new())));
            }
            let n = rng.randint(0, 3);
            let mut pairs: Vec<(Value, Value)> = Vec::new();
            for _ in 0..n {
                let k = gen_value(et, rng, prog, depth + 1);
                if !pairs.iter().any(|(ek, _)| crate::val::py_eq(ek, &k)) {
                    pairs.push((k, Value::Bool(true)));
                }
            }
            Value::Dict(std::rc::Rc::new(std::cell::RefCell::new(pairs)))
        }
        Ty::Result(ok_t, err_t) => {
            if rng.random() < 0.5 {
                crate::val::result_ok_value(gen_value(ok_t, rng, prog, depth + 1))
            } else {
                crate::val::result_err_of(gen_value(err_t, rng, prog, depth + 1))
            }
        }
        Ty::Opt(inner) => {
            if rng.random() < 0.4 {
                Value::None
            } else {
                gen_value(inner, rng, prog, depth + 1)
            }
        }
        Ty::Enum(_, variants) => {
            let vs: Vec<String> = if variants.is_empty() {
                vec!["A".to_string()]
            } else {
                variants.clone()
            };
            let idx = rng.choice_index(vs.len());
            Value::Enum(vs[idx].clone())
        }
        Ty::Struct(name) => {
            let mut pairs = vec![(
                Value::Str("__type__".to_string()),
                Value::Str(name.clone()),
            )];
            if let Some(fields) = prog.struct_field_ty(name) {
                for (fname, fty) in fields.clone() {
                    pairs.push((Value::Str(fname), gen_value(&fty, rng, prog, depth)));
                }
            }
            Value::dict_from_pairs(pairs)
        }
        Ty::VecT(inner, n) => {
            let mut out = Vec::new();
            for _ in 0..*n {
                out.push(gen_value(inner, rng, prog, depth));
            }
            Value::list_new(out)
        }
        Ty::Void => Value::None,
        _ => Value::Int(rng.randint(0, 100)),
    }
}

pub(crate) fn shrink_candidates(v: &Value, ty: Option<&Ty>, prog: &Prog) -> Vec<Value> {
    match v {
        Value::Bool(_) => vec![Value::Bool(false)],
        Value::Int(x) => {
            let (lo, _) = match ty {
                Some(t @ (Ty::Int(..) | Ty::Refined(..))) => bounds(t),
                _ => bounds(&Ty::Int(false, 64)),
            };
            let mut cands: Vec<i128> = Vec::new();
            let mut cur = *x;
            while cur != lo && (cur - lo).abs() > 1 {
                cur = lo + (cur - lo).div_euclid(2);
                cands.push(cur);
            }
            if lo + 1 < *x {
                cands.push(lo);
                cands.push(lo + 1);
            } else {
                cands.push(lo);
            }
            let mut seen: Vec<i128> = Vec::new();
            let mut out = Vec::new();
            for c in cands {
                if c != *x && !seen.contains(&c) {
                    seen.push(c);
                    out.push(Value::Int(c));
                }
            }
            out
        }
        Value::Float(f) => {
            let mut out = Vec::new();
            for c in [0.0, round_py(*f / 2.0, 6), 1.0, -1.0] {
                if c != *f {
                    out.push(Value::Float(c));
                }
            }
            out
        }
        Value::Str(s) => {
            let chars: Vec<char> = s.chars().collect();
            let half: String = chars[..chars.len() / 2].iter().collect();
            let minus1: String = if chars.is_empty() {
                String::new()
            } else {
                chars[..chars.len() - 1].iter().collect()
            };
            let mut out = Vec::new();
            for c in [half, minus1, String::new(), "a".to_string()] {
                if c != *s {
                    out.push(Value::Str(c));
                }
            }
            out
        }
        Value::List(rc) => {
            let items = rc.borrow().clone();
            let mut out = Vec::new();
            if !items.is_empty() {
                out.push(Value::list_new(items[..items.len() - 1].to_vec()));
                out.push(Value::list_new(items[1..].to_vec()));
                out.push(Value::list_new(Vec::new()));
                let elem_ty = match ty {
                    Some(Ty::List(e)) => Some((**e).clone()),
                    _ => None,
                };
                for (i, elem) in items.iter().enumerate() {
                    for c in shrink_candidates(elem, elem_ty.as_ref(), prog) {
                        let mut nv = items.clone();
                        nv[i] = c;
                        out.push(Value::list_new(nv));
                    }
                }
            }
            out
        }
        Value::Dict(rc) => {
            let pairs = rc.borrow().clone();
            let mut out = Vec::new();
            for (idx, (k, _)) in pairs.iter().enumerate() {
                let is_type = matches!(k, Value::Str(s) if s == "__type__");
                if is_type {
                    continue;
                }
                let mut nv = pairs.clone();
                nv.remove(idx);
                out.push(Value::dict_from_pairs(nv));
            }
            out
        }
        _ => Vec::new(),
    }
}

pub(crate) fn reqs_hold(decl: &FnDef, env: &[(String, Value)], sym: &str) -> bool {
    for r in &decl.reqs {
        match eval_contract(r, env, sym, "req") {
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    true
}

pub struct PropOutcome {
    pub ok: bool,
    pub iterations: i128,
    pub skipped: i128,
    pub error: Option<String>,
    pub blame: Option<Json>,
    pub counterexample: Vec<String>,
    pub bindings: Json,
}

pub fn run_prop<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    _prog: &Prog,
    qname: &str,
    iterations: i128,
    seed: i64,
    decl: &FnDef,
    param_tys: &[Ty],
) -> PropOutcome {
    let mut rng = PyRandom::new(seed as i128);
    let mut machine = make_machine(seed);
    let mut skipped: i128 = 0;
    let prog_ref = _prog;
    for it in 0..iterations {
        let mut args: Vec<Value> = Vec::new();
        for i in 0..decl.params.len() {
            let ty = param_tys.get(i).unwrap_or(&Ty::Any);
            args.push(gen_value(ty, &mut rng, prog_ref, 0));
        }
        let mut env: Vec<(String, Value)> = Vec::new();
        for (p, v) in decl.params.iter().zip(args.iter()) {
            env.push((p.name.clone(), v.clone()));
        }
        if !reqs_hold(decl, &env, qname) {
            skipped += 1;
            continue;
        }
        match machine.call_checked(qname, args.clone()) {
            Ok(_) => {}
            Err(trap) => {
                if trap.code == "E171" && trap.detail_kind_is_req() {
                    skipped += 1;
                    continue;
                }
                let counter = shrink(make_machine, prog_ref, qname, decl, param_tys, args, &trap);
                return PropOutcome {
                    ok: false,
                    iterations: it + 1,
                    skipped,
                    error: Some(format!("{}: {}", trap.code, trap.msg)),
                    blame: trap.detail_get("blame").cloned(),
                    counterexample: counter.iter().map(fmt_value).collect(),
                    bindings: trap
                        .detail_get("bindings")
                        .cloned()
                        .unwrap_or(Json::Object(Vec::new())),
                };
            }
        }
    }
    PropOutcome {
        ok: true,
        iterations,
        skipped,
        error: None,
        blame: None,
        counterexample: Vec::new(),
        bindings: Json::Object(Vec::new()),
    }
}

fn fails<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &Prog,
    qname: &str,
    decl: &FnDef,
    _param_tys: &[Ty],
    args: &[Value],
) -> bool {
    let mut env: Vec<(String, Value)> = Vec::new();
    for (p, v) in decl.params.iter().zip(args.iter()) {
        env.push((p.name.clone(), v.clone()));
    }
    if !reqs_hold(decl, &env, qname) {
        return false;
    }
    let mut machine = make_machine(12345);
    match machine.call_checked(qname, args.to_vec()) {
        Ok(_) => false,
        Err(t) => !(t.code == "E171" && t.detail_kind_is_req()),
    }
}

pub(crate) fn shrink<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &Prog,
    qname: &str,
    decl: &FnDef,
    param_tys: &[Ty],
    args: Vec<Value>,
    _trap: &RiftTrap,
) -> Vec<Value> {
    let mut best = args;
    let mut improved = true;
    let mut rounds = 0;
    while improved && rounds < 60 {
        improved = false;
        rounds += 1;
        for idx in 0..best.len() {
            let pty = param_tys.get(idx);
            for cand in shrink_candidates(&best[idx], pty, prog) {
                let mut trial = best.clone();
                trial[idx] = cand;
                if fails(make_machine, prog, qname, decl, param_tys, &trial) {
                    best = trial;
                    improved = true;
                    break;
                }
            }
        }
    }
    best
}

pub struct VerifyOutcome {
    pub ok: bool,
    pub states: i128,
    pub seed: Option<i128>,
    pub error: Option<String>,
    pub blame: Option<Json>,
    pub bindings: Json,
    pub schedule: Option<Vec<(i64, Json)>>,
    pub choices: Option<Vec<i64>>,
}

fn has_branching(record: &[crate::machine::SchedRecord]) -> bool {
    record.iter().any(|r| r.runnable.len() > 1)
}

fn explore_schedules<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    qname: &str,
    seed: i64,
    max_schedules: i128,
) -> (Option<RiftTrap>, Vec<crate::machine::SchedRecord>, i128) {
    let mut stack: Vec<Vec<i64>> = vec![Vec::new()];
    let mut nodes: i128 = 0;
    while !stack.is_empty() && nodes < max_schedules {
        let prefix = stack.pop().unwrap();
        let mut machine = make_machine(seed);
        machine.sched_choices = Some(prefix.clone());
        machine.sched_record = Vec::new();
        nodes += 1;
        match machine.call(qname, Vec::new()) {
            Ok(_) => {}
            Err(trap) => {
                return (Some(trap), std::mem::take(&mut machine.sched_record), nodes);
            }
        }
        let rec = &machine.sched_record;
        for idx in prefix.len()..rec.len() {
            let runnable = &rec[idx].runnable;
            let chosen = rec[idx].task;
            let alts: Vec<i64> = runnable.iter().cloned().filter(|t| *t != chosen).collect();
            if !alts.is_empty() {
                let base: Vec<i64> = rec[..idx].iter().map(|r| r.task).collect();
                for alt in alts.iter().rev() {
                    let mut v = base.clone();
                    v.push(*alt);
                    stack.push(v);
                }
                break;
            }
        }
    }
    (None, Vec::new(), nodes)
}

fn shrink_schedule<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    qname: &str,
    seed: i64,
    choices: &[i64],
) -> (Vec<i64>, Vec<crate::machine::SchedRecord>) {
    for k in 0..choices.len() {
        let mut machine = make_machine(seed);
        machine.sched_choices = Some(choices[..k].to_vec());
        machine.sched_record = Vec::new();
        if machine.call(qname, Vec::new()).is_err() {
            return (choices[..k].to_vec(), std::mem::take(&mut machine.sched_record));
        }
    }
    let mut machine = make_machine(seed);
    machine.sched_choices = Some(choices.to_vec());
    machine.sched_record = Vec::new();
    if machine.call(qname, Vec::new()).is_err() {
        return (choices.to_vec(), std::mem::take(&mut machine.sched_record));
    }
    (choices.to_vec(), Vec::new())
}

pub fn run_verify<'a>(make_machine: &dyn Fn(i64) -> Machine<'a>, qname: &str) -> VerifyOutcome {
    let mut explored: i128 = 0;
    for s in 0..16i64 {
        let mut machine = make_machine(s);
        machine.sched_choices = Some(Vec::new());
        machine.sched_record = Vec::new();
        match machine.call(qname, Vec::new()) {
            Ok(_) => {
                explored += 1;
            }
            Err(trap) => {
                let bindings = trap
                    .detail_get("bindings")
                    .cloned()
                    .unwrap_or(Json::Object(Vec::new()));
                return VerifyOutcome {
                    ok: false,
                    states: explored,
                    seed: Some(s as i128),
                    error: Some(format!("{}: {}", trap.code, trap.msg)),
                    blame: trap.detail_get("blame").cloned(),
                    bindings,
                    schedule: None,
                    choices: None,
                };
            }
        }
        if has_branching(&machine.sched_record) {
            let (trap, record, nodes) = explore_schedules(make_machine, qname, s, 64);
            explored += nodes;
            if let Some(trap) = trap {
                let choices: Vec<i64> = record.iter().map(|r| r.task).collect();
                let (short, srecord) = shrink_schedule(make_machine, qname, s, &choices);
                let schedule: Vec<(i64, Json)> = srecord
                    .iter()
                    .map(|r| (r.task, r.event.clone().unwrap_or(Json::Null)))
                    .collect();
                let bindings = trap
                    .detail_get("bindings")
                    .cloned()
                    .unwrap_or(Json::Object(Vec::new()));
                return VerifyOutcome {
                    ok: false,
                    states: explored,
                    seed: Some(s as i128),
                    error: Some(format!("{}: {}", trap.code, trap.msg)),
                    blame: trap.detail_get("blame").cloned(),
                    bindings,
                    schedule: Some(schedule),
                    choices: Some(short),
                };
            }
        }
    }
    VerifyOutcome {
        ok: true,
        states: explored,
        seed: None,
        error: None,
        blame: None,
        bindings: Json::Object(Vec::new()),
        schedule: None,
        choices: None,
    }
}

pub fn val_to_string(v: &Value) -> String {
    py_str(v)
}
