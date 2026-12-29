//! Differential equivalence (`@equiv` / `rift equiv`), mirroring
//! Python `equiv.py`.
//!
//! Tier-1: seeded prop-style fuzzing feeding identical inputs to
//! the old and new fn, each on a fresh identical deterministic
//! machine (same seed, no ambient mocks — the two calls face
//! exactly the same effect world), comparing return value
//! (interp equality), trap code, and captured output lines.
//! Inputs must satisfy both fns' reqs. A divergence is greedily
//! shrunk. Tier-2 (Z3, in `prove::prove_equiv`) proves
//! value-equivalence over the modelled subset or yields a
//! concrete counterexample, confirmed here through the
//! interpreter before it is believed.

use rift_core::ast::{FnDef, Item};
use rift_core::json::Json;
use rift_core::types::{Prog, Ty};

use crate::fuzz::{bounds, gen_value, reqs_hold, shrink_candidates};
use crate::machine::Machine;
use crate::rng::PyRandom;
use crate::val::{fmt_value, py_eq, Value};

/// Resolve a user fn reference to a qualified `mod::fn` name.
pub fn resolve_qname(prog: &Prog, name: &str, prefer_module: Option<&str>) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let cand = if !name.contains("::") && name.matches('.').count() == 1 {
        name.replace('.', "::")
    } else {
        name.to_string()
    };
    if prog.fns.contains_key(&cand) {
        return Some(cand);
    }
    if let Some(m) = prefer_module {
        let q = format!("{}::{}", m, cand);
        if prog.fns.contains_key(&q) {
            return Some(q);
        }
    }
    let hits: Vec<&String> = prog
        .fns
        .keys()
        .filter(|q| q.rsplit("::").next().unwrap_or("") == cand)
        .collect();
    if hits.len() == 1 {
        Some(hits[0].clone())
    } else {
        None
    }
}

fn find_decl(prog: &Prog, qname: &str) -> Option<FnDef> {
    if let Some(d) = prog.fns.get(qname).and_then(|s| s.decl.clone()) {
        return Some(d);
    }
    for (mod_name, file) in &prog.modules {
        for it in &file.items {
            if let Item::Fn(d) = it {
                if format!("{}::{}", mod_name, d.name) == qname {
                    return Some(d.clone());
                }
            }
        }
    }
    None
}

fn param_tys(prog: &Prog, qname: &str, decl: &FnDef) -> Vec<Ty> {
    let mut tys: Vec<Ty> = match prog.fns.get(qname) {
        Some(sig) => sig.params.iter().map(|p| p.1.clone()).collect(),
        None => Vec::new(),
    };
    while tys.len() < decl.params.len() {
        tys.push(Ty::Any);
    }
    tys
}

fn equiv_gen(ty: &Ty, rng: &mut PyRandom, prog: &Prog) -> Value {
    // gen_value with wide ints recentered around 0 a third of the
    // time: gen_value's window is anchored at the type's lo bound
    // ([lo, lo+10000] for i64), which never exercises mid-range
    // behaviour (x > 5) that equivalence checking cares about.
    match ty {
        Ty::Int(_, _) => {
            if rng.random() < 0.35 {
                let (lo, hi) = bounds(ty);
                return Value::Int(rng.randint(-100, 100).clamp(lo, hi));
            }
        }
        Ty::Refined(base, _, _, _) if matches!(**base, Ty::Int(..)) => {
            if rng.random() < 0.35 {
                let (lo, hi) = bounds(ty);
                let (nlo, nhi) = (lo.max(-100), hi.min(100));
                if nlo <= nhi {
                    return Value::Int(rng.randint(nlo, nhi));
                }
            }
        }
        _ => {}
    }
    gen_value(ty, rng, prog, 0)
}

#[derive(Clone)]
enum Outcome {
    Value(Value),
    Trap(String, String),
    Invalid,
}

fn outcome_str(o: &Outcome) -> String {
    match o {
        Outcome::Value(v) => fmt_value(v),
        Outcome::Trap(code, msg) => format!("trap {}: {}", code, msg),
        Outcome::Invalid => "invalid".to_string(),
    }
}

fn run_outcome<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    qname: &str,
    args: &[Value],
) -> (Outcome, Vec<String>) {
    let mut machine = make_machine(12345);
    let before = machine.ctx.out.len();
    match machine.call_checked(qname, args.to_vec()) {
        Ok(v) => (Outcome::Value(v), machine.ctx.out[before..].to_vec()),
        Err(t) => {
            let out = machine.ctx.out[before..].to_vec();
            if t.code == "E171" && t.detail_kind_is_req() {
                (Outcome::Invalid, out)
            } else {
                (Outcome::Trap(t.code.clone(), t.msg.clone()), out)
            }
        }
    }
}

fn differs(a: &(Outcome, Vec<String>), b: &(Outcome, Vec<String>)) -> bool {
    if matches!(a.0, Outcome::Invalid) || matches!(b.0, Outcome::Invalid) {
        return false;
    }
    match (&a.0, &b.0) {
        (Outcome::Value(x), Outcome::Value(y)) => {
            if !py_eq(x, y) {
                return true;
            }
        }
        (Outcome::Trap(c1, _), Outcome::Trap(c2, _)) => {
            if c1 != c2 {
                return true;
            }
        }
        _ => return true,
    }
    a.1 != b.1
}

fn reqs_ok(decl: &FnDef, args: &[Value], qname: &str) -> bool {
    let env: Vec<(String, Value)> = decl
        .params
        .iter()
        .zip(args.iter())
        .map(|(p, v)| (p.name.clone(), v.clone()))
        .collect();
    reqs_hold(decl, &env, qname)
}

type Pair = ((Outcome, Vec<String>), (Outcome, Vec<String>));

fn diverges<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    old_q: &str,
    new_q: &str,
    old_decl: &FnDef,
    new_decl: &FnDef,
    args: &[Value],
) -> Option<Pair> {
    if !reqs_ok(old_decl, args, old_q) || !reqs_ok(new_decl, args, new_q) {
        return None;
    }
    let oa = run_outcome(make_machine, old_q, args);
    let ob = run_outcome(make_machine, new_q, args);
    if differs(&oa, &ob) {
        Some((oa, ob))
    } else {
        None
    }
}

fn local_candidates(v: &Value, ty: Option<&Ty>) -> Vec<Value> {
    let x = match v {
        Value::Int(i) => *i,
        _ => return Vec::new(),
    };
    let (lo, hi) = match ty {
        Some(t @ Ty::Int(..)) => bounds(t),
        Some(t @ Ty::Refined(base, _, _, _)) if matches!(**base, Ty::Int(..)) => bounds(t),
        _ => (i128::MIN, i128::MAX),
    };
    let mut out: Vec<Value> = Vec::new();
    for cand in [0i128, 1, -1, x.div_euclid(2), x - 1, x + 1] {
        if cand == x || cand < lo || cand > hi {
            continue;
        }
        let val = Value::Int(cand);
        if !out.iter().any(|u| py_eq(u, &val)) {
            out.push(val);
        }
    }
    out
}

fn shrink_to<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &Prog,
    old_q: &str,
    new_q: &str,
    old_decl: &FnDef,
    new_decl: &FnDef,
    param_tys: &[Ty],
    args: &[Value],
) -> (Vec<Value>, Pair) {
    let mut best: Vec<Value> = args.to_vec();
    let mut pair = diverges(make_machine, old_q, new_q, old_decl, new_decl, &best)
        .expect("shrink_to called on a diverging input");
    let mut improved = true;
    let mut rounds = 0;
    while improved && rounds < 60 {
        improved = false;
        rounds += 1;
        for idx in 0..best.len() {
            let pty = param_tys.get(idx);
            let mut cands = local_candidates(&best[idx], pty);
            cands.extend(shrink_candidates(&best[idx], pty, prog));
            for cand in cands {
                // Int steps must strictly approach 0, otherwise
                // v+1-style candidates oscillate (7 -> 6 -> 7 ...).
                if let (Value::Int(cur), Value::Int(c)) = (&best[idx], &cand) {
                    if c.unsigned_abs() >= cur.unsigned_abs() {
                        continue;
                    }
                }
                let mut trial = best.clone();
                trial[idx] = cand;
                if let Some(got) =
                    diverges(make_machine, old_q, new_q, old_decl, new_decl, &trial)
                {
                    best = trial;
                    pair = got;
                    improved = true;
                    break;
                }
            }
        }
    }
    (best, pair)
}

/// Tier-1 differential fuzz outcome (mirrors Python run_equiv_fuzz).
pub struct EquivFuzzOutcome {
    pub status: String,
    pub iterations: i128,
    pub skipped: i128,
    pub counterexample: Option<Vec<String>>,
    pub counterexample_values: Vec<Value>,
    pub old_outcome: Option<String>,
    pub new_outcome: Option<String>,
    pub old_out: Option<Vec<String>>,
    pub new_out: Option<Vec<String>>,
    pub error: Option<String>,
}

pub fn run_equiv_fuzz<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &'a Prog,
    old_q: &str,
    new_q: &str,
    iterations: i128,
    seed: i64,
) -> EquivFuzzOutcome {
    let mut out = EquivFuzzOutcome {
        status: "equivalent".to_string(),
        iterations,
        skipped: 0,
        counterexample: None,
        counterexample_values: Vec::new(),
        old_outcome: None,
        new_outcome: None,
        old_out: None,
        new_out: None,
        error: None,
    };
    let old_decl = find_decl(prog, old_q);
    let new_decl = find_decl(prog, new_q);
    let (old_decl, new_decl) = match (old_decl, new_decl) {
        (Some(o), Some(n)) => (o, n),
        (o, _n) => {
            out.status = "error".to_string();
            let bad = if o.is_none() { old_q } else { new_q };
            out.error = Some(format!("equiv target not found: {}", bad));
            return out;
        }
    };
    if old_decl.params.len() != new_decl.params.len() {
        out.status = "error".to_string();
        out.error = Some(format!(
            "signature mismatch: '{}' takes {} params, '{}' takes {}",
            old_q,
            old_decl.params.len(),
            new_q,
            new_decl.params.len()
        ));
        return out;
    }
    let param_tys = param_tys(prog, old_q, &old_decl);
    let mut rng = PyRandom::new(seed as i128);
    for it in 0..iterations {
        let mut args: Vec<Value> = Vec::new();
        for i in 0..old_decl.params.len() {
            let ty = param_tys.get(i).cloned().unwrap_or(Ty::Any);
            args.push(equiv_gen(&ty, &mut rng, prog));
        }
        let got = diverges(make_machine, old_q, new_q, &old_decl, &new_decl, &args);
        match got {
            None => {
                if !reqs_ok(&old_decl, &args, old_q) || !reqs_ok(&new_decl, &args, new_q) {
                    out.skipped += 1;
                }
            }
            Some(_) => {
                let (best, pair) = shrink_to(
                    make_machine,
                    prog,
                    old_q,
                    new_q,
                    &old_decl,
                    &new_decl,
                    &param_tys,
                    &args,
                );
                out.status = "divergent".to_string();
                out.iterations = it + 1;
                out.counterexample =
                    Some(best.iter().map(fmt_value).collect());
                out.counterexample_values = best;
                out.old_outcome = Some(outcome_str(&pair.0.0));
                out.new_outcome = Some(outcome_str(&pair.1.0));
                if pair.0.1 != pair.1.1 {
                    out.old_out = Some(pair.0.1.clone());
                    out.new_out = Some(pair.1.1.clone());
                }
                return out;
            }
        }
    }
    out
}

/// Full equivalence verdict payload (mirrors Python run_equiv).
/// Key order matches the Python dict exactly for JSON parity.
pub struct EquivPayload {
    pub old: String,
    pub new: String,
    pub status: String,
    pub tier2: Option<String>,
    pub iterations: i128,
    pub skipped: i128,
    pub counterexample: Option<Vec<String>>,
    pub old_outcome: Option<String>,
    pub new_outcome: Option<String>,
    pub old_out: Option<Vec<String>>,
    pub new_out: Option<Vec<String>>,
    pub error: Option<String>,
}

fn str_arr(v: &Option<Vec<String>>) -> Json {
    match v {
        Some(xs) => Json::Array(xs.iter().map(|s| Json::Str(s.clone())).collect()),
        None => Json::Null,
    }
}

fn opt_str(v: &Option<String>) -> Json {
    match v {
        Some(s) => Json::Str(s.clone()),
        None => Json::Null,
    }
}

impl EquivPayload {
    pub fn pairs(&self) -> Vec<(String, Json)> {
        let mut pairs: Vec<(String, Json)> = vec![
            ("old".to_string(), Json::Str(self.old.clone())),
            ("new".to_string(), Json::Str(self.new.clone())),
            ("status".to_string(), Json::Str(self.status.clone())),
            ("tier2".to_string(), opt_str(&self.tier2)),
            ("iterations".to_string(), Json::Int(self.iterations)),
            ("skipped".to_string(), Json::Int(self.skipped)),
            ("counterexample".to_string(), str_arr(&self.counterexample)),
            ("old_outcome".to_string(), opt_str(&self.old_outcome)),
            ("new_outcome".to_string(), opt_str(&self.new_outcome)),
        ];
        if self.old_out.is_some() {
            pairs.push(("old_out".to_string(), str_arr(&self.old_out)));
            pairs.push(("new_out".to_string(), str_arr(&self.new_out)));
        }
        if let Some(e) = &self.error {
            pairs.push(("error".to_string(), Json::Str(e.clone())));
        }
        pairs
    }

    pub fn to_json(&self) -> Json {
        Json::Object(self.pairs())
    }
}

fn json_to_value(j: &Json) -> Option<Value> {
    match j {
        Json::Int(i) => Some(Value::Int(*i)),
        Json::Bool(b) => Some(Value::Bool(*b)),
        _ => None,
    }
}

pub fn run_equiv<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &'a Prog,
    old_q: &str,
    new_q: &str,
    prove: bool,
    iterations: i128,
    seed: i64,
) -> EquivPayload {
    let mut payload = EquivPayload {
        old: old_q.to_string(),
        new: new_q.to_string(),
        status: "unknown".to_string(),
        tier2: None,
        iterations,
        skipped: 0,
        counterexample: None,
        old_outcome: None,
        new_outcome: None,
        old_out: None,
        new_out: None,
        error: None,
    };
    if prove {
        let eq = crate::prove::prove_equiv(prog, old_q, new_q, false);
        payload.tier2 = Some(eq.status.clone());
        if eq.status == "proved" {
            payload.status = "proved".to_string();
            payload.iterations = 0;
            return payload;
        }
        if eq.status == "refuted" {
            let mut cx_args: Option<Vec<Value>> = Some(Vec::new());
            for j in &eq.counterexample_args {
                match json_to_value(j) {
                    Some(v) => cx_args.as_mut().unwrap().push(v),
                    None => {
                        cx_args = None;
                        break;
                    }
                }
            }
            if let Some(args) = cx_args {
                let old_decl = find_decl(prog, old_q);
                let new_decl = find_decl(prog, new_q);
                if let (Some(od), Some(nd)) = (old_decl, new_decl) {
                    let conf = diverges(make_machine, old_q, new_q, &od, &nd, &args);
                    if conf.is_some() {
                        let ptys = param_tys(prog, old_q, &od);
                        let (best, pair) = shrink_to(
                            make_machine,
                            prog,
                            old_q,
                            new_q,
                            &od,
                            &nd,
                            &ptys,
                            &args,
                        );
                        payload.status = "refuted".to_string();
                        payload.counterexample =
                            Some(best.iter().map(fmt_value).collect());
                        payload.old_outcome = Some(outcome_str(&pair.0.0));
                        payload.new_outcome = Some(outcome_str(&pair.1.0));
                        if pair.0.1 != pair.1.1 {
                            payload.old_out = Some(pair.0.1.clone());
                            payload.new_out = Some(pair.1.1.clone());
                        }
                        return payload;
                    }
                }
            }
            // Model counterexample did not reproduce under the
            // interpreter: fall through to fuzz.
        }
    }
    let fz = run_equiv_fuzz(make_machine, prog, old_q, new_q, iterations, seed);
    payload.iterations = fz.iterations;
    payload.skipped = fz.skipped;
    if fz.status == "error" {
        payload.status = "error".to_string();
        payload.error = fz.error;
        return payload;
    }
    payload.status = fz.status;
    if payload.status == "divergent" {
        payload.counterexample = fz.counterexample;
        payload.old_outcome = fz.old_outcome;
        payload.new_outcome = fz.new_outcome;
        if fz.old_out.is_some() {
            payload.old_out = fz.old_out;
            payload.new_out = fz.new_out;
        }
    }
    payload
}

/// Confirm a concrete input diverges; returns rendered outcomes
/// (mirrors Python check_pair_on_args).
pub fn check_pair_on_args<'a>(
    make_machine: &dyn Fn(i64) -> Machine<'a>,
    prog: &'a Prog,
    old_q: &str,
    new_q: &str,
    args: &[Value],
) -> Option<(String, String)> {
    let old_decl = find_decl(prog, old_q)?;
    let new_decl = find_decl(prog, new_q)?;
    let got = diverges(make_machine, old_q, new_q, &old_decl, &new_decl, args)?;
    Some((outcome_str(&got.0.0), outcome_str(&got.1.0)))
}
