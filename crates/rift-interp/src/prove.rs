//! Tier-2 verification — Rust transcription of `src/rift/prove.py`
//! (the symbolic-execution / obligations / @total layer; the solver
//! transport lives in [`crate::smt`]).
//!
//! Modes: integer (`@verify`, QF_LIA with explicit length variables)
//! and bitvector (`@verify(bv)`, QF_BV 64-bit with overflow
//! obligations). Body modelling is a straight-line symbolic
//! execution over the AST; anything outside the translatable subset
//! is counted as `unsupported` instead of being dropped silently.
//!
//! Compositional opaque calls (v0.4 #5): a call to any known callee
//! is summarised — the callee's `req` clauses become caller
//! obligations (proved BEFORE its `ens` is assumed), the result is
//! a fresh variable constrained by the return-type invariants
//! (refined ranges honored in both modes) and by the modelled
//! `ens` clauses with `old(param)` rewritten to the caller's
//! pre-call argument SMT, and only mutable (collection) arguments
//! are havoced. Branch-local summary assumptions are kept in a
//! path-local assert list and guarded on merge, so assumptions
//! derived under one branch never leak into another context.
//! E232 (SMT unknown) falls back to Tier-1 prop-fuzzing in
//! `prove_program` (opt-in via a machine factory): a fuzz
//! counterexample refutes (E230) while a clean fuzz run is
//! `unproved_fuzz_ok` — never `proved`, so it can never elide
//! checks in cgen (only SMT unsat does that).

use std::collections::{HashMap, HashSet};

use rift_core::ast::{Attr, CasePayload, Expr, ExprItem, ExprValue, FnDef, Param, Stmt, TyRef};
use rift_core::fmt::format_expr;
use rift_core::json::Json;
use rift_core::types::{FnSig, Prog, Ty};

use crate::contracts::{extract_old_args, old_key};
use crate::smt;

const I64_MIN: i128 = -9223372036854775808;
const I64_MAX: i128 = 9223372036854775807;
const U64_MASK: u128 = (1u128 << 64) - 1;

// ---------------------------------------------------------------- helpers
fn lit(v: i128, bv: bool) -> String {
    if bv {
        format!("(_ bv{} 64)", (v as u128) & U64_MASK)
    } else {
        v.to_string()
    }
}

fn ty_prim(ty: Option<&TyRef>) -> &str {
    match ty {
        Some(t) => t.name.as_str(),
        None => "",
    }
}

fn ty_is_collection(ty: Option<&TyRef>) -> bool {
    match ty {
        None => false,
        Some(t) => {
            t.name == "list" || t.name == "str" || t.name.starts_with('[')
        }
    }
}

/// Summary modelling class for a resolved checker `Ty`:
/// `Int(signed)` | `Bool` | `Len` | `None` (unmodelled).
fn classify_ty(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Int(..) => Some("int"),
        Ty::Bool => Some("bool"),
        Ty::Refined(base, ..) => match **base {
            Ty::Int(..) => Some("int"),
            Ty::Str => Some("len"),
            _ => None,
        },
        Ty::List(_) | Ty::Str => Some("len"),
        _ => None,
    }
}

fn sig_ret_signed(ty: &Ty) -> bool {
    match ty {
        Ty::Int(s, _) => *s,
        Ty::Refined(base, ..) => sig_ret_signed(base),
        _ => false,
    }
}

fn ty_signed(ty: Option<&TyRef>) -> bool {
    let n = ty_prim(ty);
    ["i64", "i32", "i16", "i8"].contains(&n)
        || (n.len() > 1
            && n.starts_with('i')
            && n[1..].chars().all(|c| c.is_ascii_digit()))
}

#[derive(Debug)]
struct Unsupported;
type XResult<T> = Result<T, Unsupported>;

/// (smt, is_bool, signed)
type Scalar = (String, bool, bool);

enum SummaryVal {
    Len(String),
    Scalar(Scalar),
}

#[derive(Clone, PartialEq, Debug)]
enum RetScalar {
    Unknown,
    Known(Scalar),
}

/// (scalar | "unknown" | None, len_smt | None)
type RetVal = (Option<RetScalar>, Option<String>);
/// (cond_smt | None, res, res_len, guarded_asserts)
type Pending = (
    Option<String>,
    Option<RetScalar>,
    Option<String>,
    Vec<String>,
);

#[derive(Clone, Default)]
struct State {
    scalar: HashMap<String, Scalar>,
    group_of: HashMap<String, String>,
    group_len: HashMap<String, String>,
    group_ver: HashMap<String, i64>,
    elem_memo: HashMap<(String, String, i64), String>,
    pending: Vec<Pending>,
    /// Path-local assumptions (summary ens/type invariants derived
    /// under this prefix); guarded on branch merge, snapshotted
    /// into each obligation.
    asserts: Vec<String>,
    ret: Option<RetVal>,
    poisoned: bool,
}

#[derive(Clone)]
#[allow(dead_code)] // tyname mirrors Python's param_meta (unread there too)
struct ParamMeta {
    kind: String, // int | bool | len | other | local
    signed: bool,
    tyname: String,
}

/// One internal obligation (goal not yet negated/solved).
#[derive(Clone, Debug)]
pub struct Obligation {
    pub kind: String,
    pub asserts: Vec<String>,
    pub line: i64,
    pub msg: String,
    pub goal: String,
    pub path: Vec<String>,
    pub fix: Option<String>, // the {"ins": ...} text
}

/// One solved obligation result (a `detail` entry).
#[derive(Clone, Debug)]
pub struct OblResult {
    pub kind: String,
    pub line: i64,
    pub msg: String,
    pub status: String,
    pub fix: Option<String>,
    pub counterexample: Option<Json>,
}

impl OblResult {
    pub fn to_json(&self) -> Json {
        let mut pairs = vec![
            ("kind".to_string(), Json::Str(self.kind.clone())),
            ("line".to_string(), Json::Int(self.line as i128)),
            ("msg".to_string(), Json::Str(self.msg.clone())),
            ("status".to_string(), Json::Str(self.status.clone())),
            (
                "fix".to_string(),
                match &self.fix {
                    Some(ins) => Json::Object(vec![(
                        "ins".to_string(),
                        Json::Str(ins.clone()),
                    )]),
                    None => Json::Null,
                },
            ),
        ];
        if let Some(ce) = &self.counterexample {
            pairs.push(("counterexample".to_string(), ce.clone()));
        }
        Json::Object(pairs)
    }
}

#[allow(dead_code)]
pub struct SymExec<'a> {
    decl: &'a FnDef,
    prog: Option<&'a Prog>,
    caller_qname: &'a str,
    bv: bool,
    total_mode: bool,
    declares: Vec<String>,
    entry_asserts: Vec<String>,
    req_asserts: Vec<String>,
    obligations: Vec<Obligation>,
    unsupported: i64,
    fresh_n: i64,
    gid_n: i64,
    old_map: HashMap<String, (String, String)>,
    param_meta: Vec<(String, ParamMeta)>,
    req_failed: bool,
    _obl_on: bool,
    body_failed: bool,
    res: Option<Scalar>,
    res_len: Option<String>,
    res_known: bool,
    final_state: State,
}

fn item_expr(it: &ExprItem) -> Option<&Expr> {
    match it {
        ExprItem::Expr(e) => Some(e),
        _ => None,
    }
}

fn first_arg(e: &Expr) -> Option<&Expr> {
    e.items.first().and_then(item_expr)
}

impl<'a> SymExec<'a> {
    pub fn final_state(&self) -> &State {
        &self.final_state
    }

    fn new(decl: &'a FnDef, bv: bool, total_mode: bool) -> Self {
        Self::new_at(decl, bv, total_mode, None, "")
    }

    fn new_at(
        decl: &'a FnDef,
        bv: bool,
        total_mode: bool,
        prog: Option<&'a Prog>,
        caller_qname: &'a str,
    ) -> Self {
        SymExec {
            decl,
            prog,
            caller_qname,
            bv,
            total_mode,
            declares: Vec::new(),
            entry_asserts: Vec::new(),
            req_asserts: Vec::new(),
            obligations: Vec::new(),
            unsupported: 0,
            fresh_n: 0,
            gid_n: 0,
            old_map: HashMap::new(),
            param_meta: Vec::new(),
            req_failed: false,
            _obl_on: true,
            body_failed: false,
            res: None,
            res_len: None,
            res_known: false,
            final_state: State::default(),
        }
    }

    /// (qname, FnSig) for a plain `g(args)` or dotted `mod.g(args)`
    /// call in the program, else None. Caller-module first, then a
    /// unique short-name match.
    fn resolve_callee(&self, expr: &Expr) -> Option<(String, &FnSig)> {
        let prog = self.prog?;
        let callee = expr.a.as_deref()?;
        let mut cands: Vec<String> = Vec::new();
        if callee.kind == "var" {
            if let Some(v) = callee.value.as_str() {
                let module = self.caller_qname.split("::").next().unwrap_or("");
                if !module.is_empty() {
                    cands.push(format!("{}::{}", module, v));
                }
                cands.push(v.to_string());
            }
        } else if callee.kind == "field" {
            if let (Some(r), Some(fd)) = (callee.a.as_deref(), callee.value.as_str()) {
                if r.kind == "var" {
                    if let Some(rv) = r.value.as_str() {
                        cands.push(format!("{}::{}", rv, fd));
                        cands.push(format!("std::{}::{}", rv, fd));
                    }
                }
            }
        }
        for q in &cands {
            if let Some(sig) = prog.fns.get(q) {
                return Some((q.clone(), sig));
            }
        }
        if callee.kind == "var" {
            if let Some(v) = callee.value.as_str() {
                let hits: Vec<&String> = prog
                    .fns
                    .keys()
                    .filter(|q| q.rsplit("::").next() == Some(v))
                    .collect();
                if hits.len() == 1 {
                    let q = hits[0].clone();
                    return Some((q.clone(), prog.fns.get(&q).unwrap()));
                }
            }
        }
        None
    }

    /// Type-invariant asserts for a fresh summary result of type
    /// `ty` (refined ranges honored in both modes; narrow/wide
    /// int ranges so fresh results are usable).
    fn range_asserts(&self, ty: &Ty, smt: &str) -> Vec<String> {
        let mut out = Vec::new();
        let rng: Option<(i128, i128)> = match ty {
            Ty::Refined(base, r, ..) if matches!(**base, Ty::Int(..)) => Some(*r),
            Ty::Int(signed, bits) => {
                let b = *bits as u32;
                if b >= 64 {
                    if *signed {
                        Some((I64_MIN, I64_MAX))
                    } else {
                        Some((0, U64_MASK as i128))
                    }
                } else if *signed {
                    Some((-(1i128 << (b - 1)), (1i128 << (b - 1)) - 1))
                } else {
                    Some((0, (1i128 << b) - 1))
                }
            }
            _ => None,
        };
        if let Some((lo, hi)) = rng {
            if self.bv {
                if lo >= 0 {
                    out.push(format!("(bvule {} {})", smt, lit(hi, true)));
                    if lo > 0 {
                        out.push(format!("(bvuge {} {})", smt, lit(lo, true)));
                    }
                } else {
                    out.push(format!(
                        "(and (bvsle {} {}) (bvsge {} {}))",
                        smt,
                        lit(hi, true),
                        smt,
                        lit(lo, true)
                    ));
                }
            } else {
                out.push(format!("(and (>= {} {}) (<= {} {}))", smt, lo, smt, hi));
            }
        }
        out
    }

    fn meta_get(&self, name: &str) -> Option<&ParamMeta> {
        self.param_meta.iter().find(|(n, _)| n == name).map(|(_, m)| m)
    }

    fn meta_get_mut(&mut self, name: &str) -> Option<&mut ParamMeta> {
        self.param_meta
            .iter_mut()
            .find(|(n, _)| n == name)
            .map(|(_, m)| m)
    }

    fn fresh(&mut self, prefix: &str, sort: Option<&str>) -> String {
        self.fresh_n += 1;
        let name = format!("{}_{}", prefix, self.fresh_n);
        let sort = sort.unwrap_or(if self.bv { "(_ BitVec 64)" } else { "Int" });
        self.declares.push(format!("(declare-const {} {})", name, sort));
        name
    }

    fn new_group(&mut self, st: &mut State, len_smt: String) -> String {
        self.gid_n += 1;
        let gid = format!("g{}", self.gid_n);
        st.group_len.insert(gid.clone(), len_smt);
        st.group_ver.insert(gid.clone(), 0);
        gid
    }

    fn declare_param(&mut self, p: &Param) {
        let name = p.name.clone();
        let tyname = ty_prim(p.ty.as_ref()).to_string();
        if ty_is_collection(p.ty.as_ref()) {
            self.param_meta.push((
                name,
                ParamMeta {
                    kind: "len".to_string(),
                    signed: false,
                    tyname,
                },
            ));
            return;
        }
        if tyname == "bool" {
            self.param_meta.push((
                name.clone(),
                ParamMeta {
                    kind: "bool".to_string(),
                    signed: false,
                    tyname,
                },
            ));
            self.declares
                .push(format!("(declare-const {} Bool)", name));
            return;
        }
        if tyname == "f64" || tyname == "float" {
            self.param_meta.push((
                name,
                ParamMeta {
                    kind: "other".to_string(),
                    signed: false,
                    tyname,
                },
            ));
            return;
        }
        let signed = ty_signed(p.ty.as_ref());
        self.param_meta.push((
            name.clone(),
            ParamMeta {
                kind: "int".to_string(),
                signed,
                tyname: tyname.clone(),
            },
        ));
        let sort = if self.bv { "(_ BitVec 64)" } else { "Int" };
        self.declares
            .push(format!("(declare-const {} {})", name, sort));
        if self.bv {
            match tyname.as_str() {
                "u8" | "u16" | "u32" => {
                    let max = match tyname.as_str() {
                        "u8" => 255i128,
                        "u16" => 65535,
                        _ => 4294967295,
                    };
                    self.entry_asserts
                        .push(format!("(bvule {} {})", name, lit(max, true)));
                }
                "i8" => {
                    self.entry_asserts.push(format!(
                        "(and (bvsle {} {}) (bvsge {} {}))",
                        name,
                        lit(127, true),
                        name,
                        lit(-128, true)
                    ));
                }
                "i16" => {
                    self.entry_asserts.push(format!(
                        "(and (bvsle {} {}) (bvsge {} {}))",
                        name,
                        lit(32767, true),
                        name,
                        lit(-32768, true)
                    ));
                }
                "i32" => {
                    self.entry_asserts.push(format!(
                        "(and (bvsle {} {}) (bvsge {} {}))",
                        name,
                        lit(2147483647, true),
                        name,
                        lit(-2147483648, true)
                    ));
                }
                _ => {}
            }
        } else if ["u8", "u16", "u32", "u64"].contains(&tyname.as_str()) {
            self.entry_asserts.push(format!("(>= {} 0)", name));
        }
    }

    // ------------------------------------------------------------ lengths
    fn tx_len(
        &mut self,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<String> {
        if self.bv {
            return Err(Unsupported);
        }
        match expr.kind.as_str() {
            "paren" => {
                let a = expr.a.as_deref().ok_or(Unsupported)?;
                self.tx_len(a, st, path)
            }
            "var" => {
                let v = expr.value.as_str().unwrap_or("");
                let gid = match st.group_of.get(v) {
                    Some(g) => g.clone(),
                    None => return Err(Unsupported),
                };
                match st.group_len.get(&gid) {
                    Some(l) => Ok(l.clone()),
                    None => Err(Unsupported),
                }
            }
            "old" => {
                let inner = first_arg(expr);
                let hit = inner.and_then(|i| {
                    let k = old_key(i);
                    self.old_map.get(&k).cloned()
                });
                match hit {
                    Some((tag, smt)) if tag == "len" => Ok(smt),
                    _ => Err(Unsupported),
                }
            }
            "list" => {
                for it in expr.expr_items() {
                    if self.tx(it, st, path).is_err() {
                        self.unsupported += 1;
                    }
                }
                Ok(expr.items.len().to_string())
            }
            "call"
                if expr.a.is_some()
                    && expr.a.as_ref().unwrap().kind == "field"
                    && expr.a.as_ref().unwrap().value.as_str() == Some("slice")
                    && !expr.expr_items().is_empty() =>
            {
                let callee = expr.a.as_ref().unwrap();
                let base = callee.a.as_deref().ok_or(Unsupported)?;
                let base_len = self.tx_len(base, st, path)?;
                let items = expr.expr_items();
                let lo = self.tx(items[0], st, path)?.0;
                let hi = if items.len() > 1 {
                    self.tx(items[1], st, path)?.0
                } else {
                    base_len.clone()
                };
                let lo2 = format!(
                    "(ite (< {} 0) 0 (ite (> {} {}) {} {}))",
                    lo, lo, base_len, base_len, lo
                );
                let hi2 = format!(
                    "(ite (< {} 0) 0 (ite (> {} {}) {} {}))",
                    hi, hi, base_len, base_len, hi
                );
                Ok(format!("(ite (<= {} {}) 0 (- {} {}))", hi2, lo2, hi2, lo2))
            }
            "call" => {
                if self.prog.is_some() {
                    if let Some((qname, sig)) = self.resolve_callee(expr) {
                        if classify_ty(&sig.ret) == Some("len") {
                            let sig = sig.clone();
                            return match self._summary_call(
                                expr, st, path, &qname, &sig, true,
                            )? {
                                SummaryVal::Len(l) => Ok(l),
                                SummaryVal::Scalar(_) => Err(Unsupported),
                            };
                        }
                    }
                }
                Err(Unsupported)
            }
            _ => Err(Unsupported),
        }
    }

    // ------------------------------------------------------------ scalars
    fn _obligation(
        &mut self,
        kind: &str,
        expr: &Expr,
        goal: String,
        path: &[String],
        msg: String,
        fix: Option<String>,
    ) {
        self.obligations.push(Obligation {
            kind: kind.to_string(),
            asserts: Vec::new(),
            line: expr.span.line as i64,
            msg,
            goal,
            path: path.to_vec(),
            fix,
        });
    }

    fn _obligation_with(
        &mut self,
        kind: &str,
        expr: &Expr,
        goal: String,
        path: &[String],
        msg: String,
        fix: Option<String>,
        asserts: Vec<String>,
    ) {
        self.obligations.push(Obligation {
            kind: kind.to_string(),
            asserts,
            line: expr.span.line as i64,
            msg,
            goal,
            path: path.to_vec(),
            fix,
        });
    }

    fn _record_overflow(
        &mut self,
        expr: &Expr,
        result: &str,
        a: &str,
        b: &str,
        op: &str,
        signed: bool,
        path: &[String],
        asserts: Vec<String>,
    ) {
        if !self._obl_on {
            return;
        }
        if self.bv {
            let zero = lit(0, true);
            if op == "-" && !signed {
                let goal = format!("(bvuge {} {})", a, b);
                self._obligation_with(
                    "overflow",
                    expr,
                    goal,
                    path,
                    "arithmetic '-' may underflow u64".to_string(),
                    Some(
                        "guard against 64-bit underflow (see E152)".to_string(),
                    ),
                    asserts,
                );
                return;
            }
            let bop = match op {
                "+" => "bvadd",
                "-" => "bvsub",
                _ => "bvmul",
            };
            let r = format!("({} {} {})", bop, a, b);
            let goal = if signed && op == "+" {
                // overflow iff same-sign operands yield opposite-sign result
                format!(
                    "(not (or (and (bvslt {} {}) (bvslt {} {}) (bvsge {} {})) (and (bvsge {} {}) (bvsge {} {}) (bvslt {} {}))))",
                    a, zero, b, zero, r, zero, a, zero, b, zero, r, zero
                )
            } else if signed && op == "-" {
                // overflow iff a>=0>b with r<0, or a<0<=b with r>=0
                format!(
                    "(not (or (and (bvsge {} {}) (bvslt {} {}) (bvslt {} {})) (and (bvslt {} {}) (bvsge {} {}) (bvsge {} {}))))",
                    a, zero, b, zero, r, zero, a, zero, b, zero, r, zero
                )
            } else if op == "+" {
                // unsigned add wraps iff the result falls below a
                format!("(bvuge {} {})", r, a)
            } else if signed {
                // *: full-width 128-bit compare (extracting one side
                // to 64 bits is ill-sorted and parse-fails to E232)
                format!(
                    "(= ({} ((_ sign_extend 64) {}) ((_ sign_extend 64) {})) ((_ sign_extend 64) {}))",
                    bop, a, b, r
                )
            } else {
                // unsigned *: high half of the zero-extended product is 0
                format!(
                    "(= ((_ extract 127 64) ({} ((_ zero_extend 64) {}) ((_ zero_extend 64) {}))) {})",
                    bop, a, b, zero
                )
            };
            let fix = "guard against 64-bit overflow (see E152)".to_string();
            self._obligation_with(
                "overflow",
                expr,
                goal,
                path,
                format!("arithmetic '{}' may overflow", op),
                Some(fix),
                asserts,
            );
            return;
        }
        let (goal, fix) = if signed {
            (
                format!("(and (>= {} {}) (<= {} {}))", result, I64_MIN, result, I64_MAX),
                "guard against i64 overflow (see E152)".to_string(),
            )
        } else if op == "-" {
            (
                format!("(>= {} 0)", result),
                "guard against u64 underflow (see E152)".to_string(),
            )
        } else {
            (
                format!("(and (>= {} 0) (<= {} {}))", result, result, U64_MASK),
                "guard against u64 overflow (see E152)".to_string(),
            )
        };
        self._obligation_with(
            "overflow",
            expr,
            goal,
            path,
            format!("arithmetic '{}' may overflow", op),
            Some(fix),
            asserts,
        );
    }

    fn tx(
        &mut self,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<Scalar> {
        match expr.kind.as_str() {
            "int" => {
                let v = expr.value.as_int().unwrap_or(0);
                Ok((lit(v, self.bv), false, v < 0))
            }
            "bool" => {
                let b = matches!(expr.value, rift_core::ast::ExprValue::Bool(true));
                Ok((
                    if b { "true" } else { "false" }.to_string(),
                    true,
                    false,
                ))
            }
            "paren" => {
                let a = expr.a.as_deref().ok_or(Unsupported)?;
                self.tx(a, st, path)
            }
            "var" => {
                let v = expr.value.as_str().unwrap_or("");
                match st.scalar.get(v) {
                    Some(hit) => Ok(hit.clone()),
                    None => Err(Unsupported),
                }
            }
            "old" => {
                let inner = first_arg(expr);
                let hit = inner.and_then(|i| {
                    let k = old_key(i);
                    self.old_map.get(&k).cloned()
                });
                match hit {
                    Some((tag, smt)) if tag == "scalar" => {
                        let signed = match inner {
                            Some(i) if i.kind == "var" => {
                                let nm = i.value.as_str().unwrap_or("");
                                self.meta_get(nm).map(|m| m.signed).unwrap_or(false)
                            }
                            _ => false,
                        };
                        Ok((smt, false, signed))
                    }
                    _ => Err(Unsupported),
                }
            }
            "unop" => {
                let a_expr = expr.a.as_deref().ok_or(Unsupported)?;
                let (a, isb, signed) = self.tx(a_expr, st, path)?;
                match expr.value.as_str() {
                    Some("!") => {
                        if !isb {
                            return Err(Unsupported);
                        }
                        Ok((format!("(not {})", a), true, false))
                    }
                    Some("-") => {
                        if isb {
                            return Err(Unsupported);
                        }
                        if self.bv {
                            if signed && self._obl_on {
                                self._obligation_with(
                                    "overflow",
                                    expr,
                                    format!("(not (= {} {}))", a, lit(I64_MIN, true)),
                                    path,
                                    "unary '-' may overflow i64 (INT_MIN)".to_string(),
                                    Some("guard: if a == INT_MIN the negation traps (E152)".to_string()),
                                    st.asserts.clone(),
                                );
                            }
                            Ok((format!("(bvneg {})", a), false, signed))
                        } else {
                            Ok((format!("(- {})", a), false, signed))
                        }
                    }
                    _ => Err(Unsupported),
                }
            }
            "binop" => self._tx_binop(expr, st, path),
            "index" => {
                let arr = expr.a.as_deref().ok_or(Unsupported)?;
                if arr.kind != "var" {
                    return Err(Unsupported);
                }
                let arr_name = arr.value.as_str().unwrap_or("").to_string();
                let gid = match st.group_of.get(&arr_name) {
                    Some(g) => g.clone(),
                    None => return Err(Unsupported),
                };
                let b_expr = expr.b.as_deref().ok_or(Unsupported)?;
                let idx = self.tx(b_expr, st, path)?.0;
                if self.bv {
                    return Err(Unsupported);
                }
                let ln = match st.group_len.get(&gid) {
                    Some(l) => l.clone(),
                    None => return Err(Unsupported),
                };
                let idx_txt = format_expr(b_expr, 0, 0);
                self._obligation_with(
                    "bounds",
                    expr,
                    format!("(and (>= {} 0) (< {} {}))", idx, idx, ln),
                    path,
                    format!(
                        "index {} may be out of bounds for '{}'",
                        idx_txt, arr_name
                    ),
                    Some(format!("req {} < {}.len()", idx_txt, arr_name)),
                    st.asserts.clone(),
                );
                let ver = st.group_ver.get(&gid).copied().unwrap_or(0);
                let key = (gid.clone(), idx.clone(), ver);
                let hit = match st.elem_memo.get(&key) {
                    Some(h) => h.clone(),
                    None => {
                        let h = self.fresh("elem", None);
                        st.elem_memo.insert(key, h.clone());
                        h
                    }
                };
                Ok((hit, false, false))
            }
            "call" => self._tx_call(expr, st, path),
            "force" => {
                let a = expr.a.as_deref().ok_or(Unsupported)?;
                self.tx(a, st, path)
            }
            _ => Err(Unsupported),
        }
    }

    fn _tx_binop(
        &mut self,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<Scalar> {
        let op = expr.value.as_str().unwrap_or("").to_string();
        let a_expr = expr.a.as_deref().ok_or(Unsupported)?;
        let b_expr = expr.b.as_deref().ok_or(Unsupported)?;
        let (a, ab, asg) = self.tx(a_expr, st, path)?;
        let (b, bb, bsg) = self.tx(b_expr, st, path)?;
        let signed = asg || bsg;
        match op.as_str() {
            "and" | "or" => {
                if !(ab && bb) {
                    return Err(Unsupported);
                }
                Ok((format!("({} {} {})", op, a, b), true, false))
            }
            "&" | "|" | "^" | "<<" | ">>" => {
                if !self.bv || ab || bb {
                    return Err(Unsupported);
                }
                let m = match op.as_str() {
                    "&" => "bvand",
                    "|" => "bvor",
                    "^" => "bvxor",
                    "<<" => "bvshl",
                    _ => {
                        if signed {
                            "bvashr"
                        } else {
                            "bvlshr"
                        }
                    }
                };
                Ok((format!("({} {} {})", m, a, b), false, signed))
            }
            _ => {
                if ab || bb {
                    if op == "==" {
                        return Ok((format!("(= {} {})", a, b), true, false));
                    }
                    if op == "!=" {
                        return Ok((format!("(distinct {} {})", a, b), true, false));
                    }
                    return Err(Unsupported);
                }
                match op.as_str() {
                    "+" | "-" | "*" => {
                        if self.bv {
                            let m = match op.as_str() {
                                "+" => "bvadd",
                                "-" => "bvsub",
                                _ => "bvmul",
                            };
                            let res = format!("({} {} {})", m, a, b);
                            self._record_overflow(expr, &res, &a, &b, &op, signed, path, st.asserts.clone());
                            Ok((res, false, signed))
                        } else {
                            let res = format!("({} {} {})", op, a, b);
                            self._record_overflow(expr, &res, &a, &b, &op, signed, path, st.asserts.clone());
                            Ok((res, false, signed))
                        }
                    }
                    "/" | "%" => {
                        let zero = lit(0, self.bv);
                        if self._obl_on {
                            self._obligation_with(
                                "divzero",
                                expr,
                                format!("(not (= {} {}))", b, zero),
                                path,
                                format!("divisor of '{}' may be zero", op),
                                Some(format!(
                                    "req the divisor of '{}' is non-zero",
                                    op
                                )),
                                st.asserts.clone(),
                            );
                        }
                        if self.bv {
                            if signed {
                                if op == "/" && self._obl_on {
                                    self._obligation_with(
                                        "overflow",
                                        expr,
                                        format!(
                                            "(not (and (= {} {}) (= {} {})))",
                                            a,
                                            lit(I64_MIN, true),
                                            b,
                                            lit(-1, true)
                                        ),
                                        path,
                                        "signed division INT_MIN / -1 overflows"
                                            .to_string(),
                                        Some("guard INT_MIN / -1 (E152)".to_string()),
                                        st.asserts.clone(),
                                    );
                                }
                                let m = if op == "/" { "bvsdiv" } else { "bvsrem" };
                                Ok((format!("({} {} {})", m, a, b), false, signed))
                            } else {
                                let m = if op == "/" { "bvudiv" } else { "bvurem" };
                                Ok((format!("({} {} {})", m, a, b), false, signed))
                            }
                        } else {
                            let m = if op == "/" { "div" } else { "mod" };
                            Ok((format!("({} {} {})", m, a, b), false, signed))
                        }
                    }
                    "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                        if self.bv {
                            if op == "==" {
                                return Ok((format!("(= {} {})", a, b), true, false));
                            }
                            if op == "!=" {
                                return Ok((format!("(distinct {} {})", a, b), true, false));
                            }
                            let sfx = match op.as_str() {
                                "<" => "lt",
                                "<=" => "le",
                                ">" => "gt",
                                _ => "ge",
                            };
                            let pre = if signed { "bvs" } else { "bvu" };
                            Ok((format!("({}{} {} {})", pre, sfx, a, b), true, false))
                        } else {
                            let m = match op.as_str() {
                                "==" => "=",
                                "!=" => "distinct",
                                _ => op.as_str(),
                            };
                            Ok((format!("({} {} {})", m, a, b), true, false))
                        }
                    }
                    _ => Err(Unsupported),
                }
            }
        }
    }


    /// Compositional opaque summary (v0.4 #5): prove the callee's
    /// `req` at the call site, bind a fresh result constrained by
    /// its return type, assert its modelled `ens` (`old(param)` :=
    /// the pre-call argument SMT), and havoc only mutable
    /// collection arguments. All fallible translation happens
    /// before any state mutation, so `Err` leaves `st` untouched.
    fn _summary_call(
        &mut self,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
        qname: &str,
        sig: &FnSig,
        want_len: bool,
    ) -> XResult<SummaryVal> {
        let ret_cls = match classify_ty(&sig.ret) {
            Some(c) => c,
            None => return Err(Unsupported),
        };
        if want_len != (ret_cls == "len") {
            return Err(Unsupported);
        }
        let args: Vec<&Expr> = expr.expr_items();
        if args.len() != sig.params.len() {
            return Err(Unsupported);
        }
        let mut param_cls: Vec<&'static str> = Vec::new();
        for (_pn, pty, _o, _sec) in &sig.params {
            match classify_ty(pty) {
                Some(c) => param_cls.push(c),
                None => return Err(Unsupported),
            }
        }
        if self.bv
            && (ret_cls == "len" || param_cls.iter().any(|c| *c == "len"))
        {
            return Err(Unsupported);
        }
        // translate arguments in the caller state (pre-call values)
        enum ArgVal {
            Len(String),
            Scalar(Scalar),
        }
        let mut bindings: Vec<ArgVal> = Vec::new();
        // (caller var name, param index) for collection var args:
        // havoced at apply time with the ens-side post-call symbol
        let mut havoc_vars: Vec<(String, usize)> = Vec::new();
        for (pc, argexpr) in param_cls.iter().zip(args.iter()) {
            let v = match *pc {
                "len" => ArgVal::Len(self.tx_len(argexpr, st, path)?),
                "bool" => {
                    let v = self.tx(argexpr, st, path)?;
                    if !v.1 {
                        return Err(Unsupported);
                    }
                    ArgVal::Scalar(v)
                }
                _ => {
                    let v = self.tx(argexpr, st, path)?;
                    if v.1 {
                        return Err(Unsupported);
                    }
                    ArgVal::Scalar(v)
                }
            };
            if *pc == "len" && argexpr.kind == "var" {
                havoc_vars.push((
                    argexpr.value.as_str().unwrap_or("").to_string(),
                    bindings.len(),
                ));
            }
            bindings.push(v);
        }
        let pnames: Vec<String> = match &sig.decl {
            Some(d) if d.params.len() == args.len() => {
                d.params.iter().map(|pp| pp.name.clone()).collect()
            }
            _ => sig.params.iter().map(|pp| pp.0.clone()).collect(),
        };
        // substitution environment: callee params := argument SMTs
        let mut cst = State::default();
        for (pname, val) in pnames.iter().zip(bindings.iter()) {
            match val {
                ArgVal::Len(l) => {
                    let gid = self.new_group(&mut cst, l.clone());
                    cst.group_of.insert(pname.clone(), gid);
                }
                ArgVal::Scalar(sc) => {
                    cst.scalar.insert(pname.clone(), sc.clone());
                }
            }
        }
        // One fresh post-call length symbol per collection param.
        // ens translation must see post-call xs.len() as THIS (the
        // callee may have mutated xs) while old(xs) still binds to
        // the pre-call argument SMT above; at apply time the same
        // symbol becomes the caller's havoced group length for var
        // arguments, so ens facts about post-call xs.len() connect.
        // (Binding ens xs.len() to the pre-call length instead would
        // turn a true ens like xs.len() == old(xs).len() + 1 into a
        // false assumption and prove anything.)
        let mut new_asserts: Vec<String> = Vec::new();
        let mut havoc_lens: Vec<Option<String>> = Vec::new();
        for val in bindings.iter() {
            match val {
                ArgVal::Len(_) => {
                    let h = self.fresh("havoclen", None);
                    new_asserts.push(format!("(>= {} 0)", h));
                    havoc_lens.push(Some(h));
                }
                ArgVal::Scalar(_) => havoc_lens.push(None),
            }
        }
        // callee req clauses -> call-site obligations (translated
        // now, recorded at apply time; unmodelled req -> type-only
        // summary)
        let mut req_goals: Vec<(Expr, String)> = Vec::new();
        let mut req_ok = true;
        if let Some(d) = &sig.decl {
            if !d.reqs.is_empty() {
                let saved = self._obl_on;
                self._obl_on = false;
                let mut empty_path: Vec<String> = Vec::new();
                for r in &d.reqs {
                    match self.tx(r, &mut cst, &mut empty_path) {
                        Ok((v, isb, _)) if isb => req_goals.push((r.clone(), v)),
                        _ => {
                            req_ok = false;
                            req_goals.clear();
                            break;
                        }
                    }
                }
                self._obl_on = saved;
            }
        }
        // fresh result + return-type invariants
        let mut res_scalar: Option<Scalar> = None;
        let mut res_len: Option<String> = None;
        if ret_cls == "len" {
            let rl = self.fresh("reslen", None);
            new_asserts.push(format!("(>= {} 0)", rl));
            if let Ty::Refined(base, _r, min_len, _nm) = &sig.ret {
                if matches!(**base, Ty::Str) && *min_len > 0 {
                    new_asserts.push(format!("(>= {} {})", rl, min_len));
                }
            }
            res_len = Some(rl);
        } else if ret_cls == "bool" {
            let f = self.fresh("res", Some("Bool"));
            res_scalar = Some((f, true, false));
        } else {
            let rs = self.fresh("res", None);
            new_asserts.extend(self.range_asserts(&sig.ret, &rs));
            res_scalar = Some((rs, false, ret_cls == "int" && sig_ret_signed(&sig.ret)));
        }
        // modelled ens clauses -> path-local assumptions (each
        // clause skipped cleanly when unmodelled: fewer assumes is
        // always sound)
        if let Some(d) = &sig.decl {
            if req_ok && !d.enss.is_empty() {
                let mut est = cst.clone();
                for (pname, h) in pnames.iter().zip(havoc_lens.iter()) {
                    if let Some(h) = h {
                        if let Some(gid) = est.group_of.get(pname).cloned() {
                            est.group_len.insert(gid, h.clone());
                        }
                    }
                }
                if let Some(sc) = &res_scalar {
                    est.scalar.insert("res".to_string(), sc.clone());
                }
                if let Some(rl) = &res_len {
                    let gid = self.new_group(&mut est, rl.clone());
                    est.group_of.insert("res".to_string(), gid);
                }
                let mut swapped = self.old_map.clone();
                for (pname, val) in pnames.iter().zip(bindings.iter()) {
                    let key = crate::contracts::old_var_key(pname);
                    match val {
                        ArgVal::Len(l) => {
                            swapped.insert(key, ("len".to_string(), l.clone()));
                        }
                        ArgVal::Scalar(sc) if !sc.1 => {
                            swapped.insert(key, ("scalar".to_string(), sc.0.clone()));
                        }
                        _ => {}
                    }
                }
                let saved_map = std::mem::replace(&mut self.old_map, swapped);
                let saved = self._obl_on;
                self._obl_on = false;
                let mut empty_path: Vec<String> = Vec::new();
                for e in &d.enss {
                    if let Ok((v, isb, _)) = self.tx(e, &mut est, &mut empty_path) {
                        if isb {
                            new_asserts.push(v);
                        }
                    }
                }
                self._obl_on = saved;
                self.old_map = saved_map;
            }
        }
        // ---- apply effects (nothing fallible past here) ----
        if req_ok {
            for (r, goal) in &req_goals {
                self._obligation_with(
                    "req",
                    expr,
                    goal.clone(),
                    path,
                    format!(
                        "call to {} may violate its req: {}",
                        qname,
                        expr_text(r)
                    ),
                    Some(format!(
                        "add a req ruling out the counterexample, or fix the argument (see {})",
                        qname
                    )),
                    st.asserts.clone(),
                );
            }
        }
        st.asserts.extend(new_asserts);
        // havoc only mutable/aliased (collection) var arguments,
        // reusing the ens-side post-call symbols; immutable scalar
        // arguments keep their caller facts
        for (vname, idx) in &havoc_vars {
            if let Some(gid) = st.group_of.get(vname).cloned() {
                if let Some(Some(h)) = havoc_lens.get(*idx) {
                    st.group_len.insert(gid.clone(), h.clone());
                }
                let v = st.group_ver.get(&gid).copied().unwrap_or(0);
                st.group_ver.insert(gid, v + 1);
            }
        }
        Ok(match (&res_len, &res_scalar) {
            (Some(l), _) => SummaryVal::Len(l.clone()),
            (_, Some(sc)) => SummaryVal::Scalar(sc.clone()),
            _ => return Err(Unsupported),
        })
    }

    fn _tx_call(
        &mut self,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<Scalar> {
        let callee = expr.a.as_deref();
        let is_field = matches!(callee, Some(c) if c.kind == "field");
        if is_field {
            let callee = callee.unwrap();
            let method = callee.value.as_str().unwrap_or("").to_string();
            let recv = callee.a.as_deref();
            if method == "len" {
                let r = recv.ok_or(Unsupported)?;
                let l = self.tx_len(r, st, path)?;
                return Ok((l, false, false));
            }
            if method == "pop"
                && matches!(recv, Some(r) if r.kind == "var")
            {
                let name = recv.unwrap().value.as_str().unwrap_or("").to_string();
                let gid = match st.group_of.get(&name) {
                    Some(g) => g.clone(),
                    None => return Err(Unsupported),
                };
                for arg in expr.expr_items() {
                    self.tx(arg, st, path)?;
                }
                let ln = match st.group_len.get(&gid) {
                    Some(l) => l.clone(),
                    None => return Err(Unsupported),
                };
                if self.bv {
                    return Err(Unsupported);
                }
                st.group_len
                    .insert(gid.clone(), format!("(ite (> {} 0) (- {} 1) 0)", ln, ln));
                let v = st.group_ver.get(&gid).copied().unwrap_or(0);
                st.group_ver.insert(gid, v + 1);
                let f = self.fresh("pop", None);
                return Ok((f, false, false));
            }
            if method == "push"
                && matches!(recv, Some(r) if r.kind == "var")
            {
                let name = recv.unwrap().value.as_str().unwrap_or("").to_string();
                let args: Vec<&Expr> = expr.expr_items();
                self._do_push(&name, &args, st, path)?;
                return Err(Unsupported);
            }
            // other dotted shapes fall through to module summaries
        }
        if self.prog.is_some() {
            if let Some((qname, sig)) = self.resolve_callee(expr) {
                let sig = sig.clone();
                return match self._summary_call(expr, st, path, &qname, &sig, false)? {
                    SummaryVal::Scalar(sc) => Ok(sc),
                    SummaryVal::Len(_) => Err(Unsupported),
                };
            }
        }
        if self.total_mode {
            if let Some(c) = callee {
                if c.kind == "var" {
                    for a in expr.expr_items() {
                        self.tx(a, st, path)?;
                    }
                    let f = self.fresh("call", None);
                    return Ok((f, false, false));
                }
            }
        }
        Err(Unsupported)
    }

    fn _do_push(
        &mut self,
        name: &str,
        args: &[&Expr],
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<()> {
        let gid = match st.group_of.get(name) {
            Some(g) => g.clone(),
            None => return Err(Unsupported),
        };
        for arg in args {
            self.tx(arg, st, path)?;
        }
        if self.bv {
            return Err(Unsupported);
        }
        let cur = st.group_len.get(&gid).cloned().unwrap_or_default();
        st.group_len.insert(gid.clone(), format!("(+ {} 1)", cur));
        let v = st.group_ver.get(&gid).copied().unwrap_or(0);
        st.group_ver.insert(gid, v + 1);
        Ok(())
    }

    // ------------------------------------------------------------ statements
    fn _assign_value(
        &mut self,
        name: &str,
        expr: &Expr,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> XResult<()> {
        if expr.kind == "call" {
            if let Some(callee) = expr.a.as_deref() {
                if callee.kind == "field"
                    && callee.value.as_str() == Some("pop")
                    && matches!(callee.a.as_deref(), Some(r) if r.kind == "var")
                {
                    st.group_of.remove(name);
                    let v = self._tx_call(expr, st, path)?;
                    st.scalar.insert(name.to_string(), v);
                    return Ok(());
                }
            }
        }
        if expr.kind == "var" {
            let vname = expr.value.as_str().unwrap_or("").to_string();
            if let Some(gid) = st.group_of.get(&vname).cloned() {
                st.group_of.insert(name.to_string(), gid);
                st.scalar.remove(name);
                return Ok(());
            }
        }
        if expr.kind == "old" {
            let inner = first_arg(expr);
            let hit = inner.and_then(|i| {
                let k = old_key(i);
                self.old_map.get(&k).cloned()
            });
            if let Some((tag, smt)) = hit {
                if tag == "scalar" {
                    st.scalar.insert(name.to_string(), (smt, false, false));
                    st.group_of.remove(name);
                    return Ok(());
                }
            }
        }
        if expr.kind == "call" && self.prog.is_some() {
            if let Some((qname, sig)) = self.resolve_callee(expr) {
                if classify_ty(&sig.ret) == Some("len") {
                    let sig = sig.clone();
                    match self._summary_call(expr, st, path, &qname, &sig, true)? {
                        SummaryVal::Len(ln) => {
                            let gid = self.new_group(st, ln);
                            st.group_of.insert(name.to_string(), gid);
                            st.scalar.remove(name);
                            return Ok(());
                        }
                        SummaryVal::Scalar(_) => return Err(Unsupported),
                    }
                }
            }
        }
        if expr.kind == "list"
            || (expr.kind == "call"
                && matches!(expr.a.as_deref(), Some(c) if c.kind == "field" && c.value.as_str() == Some("slice")))
        {
            let ln = self.tx_len(expr, st, path)?;
            let gid = self.new_group(st, ln);
            st.group_of.insert(name.to_string(), gid);
            st.scalar.remove(name);
            return Ok(());
        }
        if expr.kind == "paren" {
            let a = expr.a.as_deref().ok_or(Unsupported)?;
            return self._assign_value(name, a, st, path);
        }
        st.group_of.remove(name);
        let v = self.tx(expr, st, path)?;
        st.scalar.insert(name.to_string(), v);
        Ok(())
    }

    /// Returns true when the block definitely returns.
    fn exec_stmts(
        &mut self,
        stmts: &[Stmt],
        st: &mut State,
        path: &mut Vec<String>,
    ) -> bool {
        for stmt in stmts {
            if self.exec_stmt(stmt, st, path) {
                return true;
            }
        }
        false
    }

    /// Returns true when the statement definitely returns.
    fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        st: &mut State,
        path: &mut Vec<String>,
    ) -> bool {
        match stmt.kind.as_str() {
            "ret" => {
                match stmt.expr.as_deref() {
                    None => {
                        st.ret = Some((None, None));
                    }
                    Some(e) => match self.tx(e, st, path) {
                        Ok(v) => {
                            st.ret = Some((Some(RetScalar::Known(v)), None));
                        }
                        Err(_) => match self.tx_len(e, st, path) {
                            Ok(ln) => {
                                st.ret = Some((None, Some(ln)));
                            }
                            Err(_) => {
                                self.unsupported += 1;
                                st.ret = Some((Some(RetScalar::Unknown), None));
                            }
                        },
                    },
                }
                true
            }
            "let" => {
                let expr_opt = stmt.expr.as_deref();
                let r = match expr_opt {
                    Some(e) => self._assign_value(&stmt.name, e, st, path),
                    None => Err(Unsupported),
                };
                if r.is_err() {
                    self.unsupported += 1;
                    st.scalar.remove(&stmt.name);
                    st.group_of.remove(&stmt.name);
                }
                false
            }
            "assign" => {
                let tgt = stmt.target.as_deref();
                match tgt {
                    Some(t) if t.kind == "var" => {
                        let tname = t.value.as_str().unwrap_or("").to_string();
                        let r = match stmt.expr.as_deref() {
                            Some(e) => self._assign_value(&tname, e, st, path),
                            None => Err(Unsupported),
                        };
                        if r.is_err() {
                            self.unsupported += 1;
                        }
                    }
                    Some(t)
                        if t.kind == "index"
                            && matches!(t.a.as_deref(), Some(a) if a.kind == "var") =>
                    {
                        let arr_name = t
                            .a
                            .as_deref()
                            .unwrap()
                            .value
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        if let Some(gid) = st.group_of.get(&arr_name).cloned() {
                            let v = st.group_ver.get(&gid).copied().unwrap_or(0);
                            st.group_ver.insert(gid, v + 1);
                        }
                        let r = (|| -> XResult<()> {
                            let e = stmt.expr.as_deref().ok_or(Unsupported)?;
                            self.tx(e, st, path)?;
                            let b = t.b.as_deref().ok_or(Unsupported)?;
                            self.tx(b, st, path)?;
                            Ok(())
                        })();
                        if r.is_err() {
                            self.unsupported += 1;
                        }
                    }
                    _ => {
                        let r = (|| -> XResult<()> {
                            let e = stmt.expr.as_deref().ok_or(Unsupported)?;
                            self.tx(e, st, path)?;
                            Ok(())
                        })();
                        if r.is_err() {
                            self.unsupported += 1;
                        }
                    }
                }
                false
            }
            "expr" => {
                let e_opt = stmt.expr.as_deref();
                if let Some(e) = e_opt {
                    let is_push = e.kind == "call"
                        && matches!(e.a.as_deref(), Some(c) if c.kind == "field" && c.value.as_str() == Some("push") && matches!(c.a.as_deref(), Some(r) if r.kind == "var"));
                    if self.prog.is_some()
                        && e.kind == "call"
                        && !matches!(e.a.as_deref(), Some(c) if c.kind == "field" && c.value.as_str() == Some("push"))
                    {
                        if let Some((qname, sig)) = self.resolve_callee(e) {
                            let sig = sig.clone();
                            let want_len = classify_ty(&sig.ret) == Some("len");
                            if self
                                ._summary_call(e, st, path, &qname, &sig, want_len)
                                .is_err()
                            {
                                self.unsupported += 1;
                            }
                            return false;
                        }
                    }
                    if is_push {
                        let callee = e.a.as_deref().unwrap();
                        let recv = callee.a.as_deref().unwrap();
                        let name = recv.value.as_str().unwrap_or("").to_string();
                        let args: Vec<&Expr> = e.expr_items();
                        if self._do_push(&name, &args, st, path).is_err() {
                            self.unsupported += 1;
                        }
                        return false;
                    }
                    if self.tx(e, st, path).is_err() {
                        self.unsupported += 1;
                    }
                }
                false
            }
            "assert" => {
                let r = (|| -> XResult<()> {
                    let e = stmt.expr.as_deref().ok_or(Unsupported)?;
                    let (cond, isb, _sg) = self.tx(e, st, path)?;
                    if !isb {
                        return Err(Unsupported);
                    }
                    let txt = format_expr(e, 0, 0);
                    self._obligation_with(
                        "assert",
                        e,
                        cond,
                        path,
                        format!("assert may fail: {}", txt),
                        Some(
                            "prove this assert with a req, or fix the condition"
                                .to_string(),
                        ),
                        st.asserts.clone(),
                    );
                    Ok(())
                })();
                if r.is_err() {
                    self.unsupported += 1;
                }
                false
            }
            "if" => self._exec_if(stmt, st, path),
            "while" => self._exec_while(stmt, st, path),
            // Stray `inv` outside a loop head: a no-op here (the
            // while handler reads it positionally).
            "inv" => false,
            _ => {
                self.unsupported += 1;
                st.poisoned = true;
                false
            }
        }
    }

    /// `while` with an inductive invariant (`inv <expr>` as the
    /// first body statement, v0.5.1): emits base (entry) and
    /// step (preservation) obligations and exports `inv ∧ ¬cond`
    /// (final-state terms) into the continuation path, so body
    /// asserts and post-loop obligations can use them — the
    /// classic Hoare triple for the loop. Without `inv` the
    /// historical behaviour is kept (unsupported + poisoned).
    fn _exec_while(&mut self, stmt: &Stmt, st: &mut State, path: &mut Vec<String>) -> bool {
        let fail_poison = |me: &mut Self, st: &mut State| {
            me.unsupported += 1;
            st.poisoned = true;
        };
        let cond_expr = match stmt.cond.as_deref() {
            Some(c) => c,
            None => {
                fail_poison(self, st);
                return false;
            }
        };
        let inv_stmt = stmt.then.first().filter(|s| s.kind == "inv");
        let inv_expr = match inv_stmt.and_then(|s| s.expr.as_deref()) {
            Some(e) => e,
            None => {
                fail_poison(self, st);
                return false;
            }
        };
        // Condition (for the unsupported count parity the tx
        // itself may record obligations side-effects identically
        // to an `if`).
        let cond = match self.tx(cond_expr, st, path) {
            Ok((c, isb, _)) if isb => c,
            _ => {
                fail_poison(self, st);
                return false;
            }
        };
        // Base: invariant translated in the pre-loop state.
        let inv_pre = {
            let mut p = path.clone();
            match self.tx(inv_expr, st, &mut p) {
                Ok((t, isb, _)) if isb => t,
                _ => {
                    fail_poison(self, st);
                    return false;
                }
            }
        };
        let inv_txt = format_expr(inv_expr, 0, 0);
        self._obligation_with(
            "invariant",
            inv_expr,
            inv_pre.clone(),
            path,
            format!("loop invariant may not hold on entry: {}", inv_txt),
            Some("strengthen the invariant or fix the pre-loop state".to_string()),
            st.asserts.clone(),
        );
        // Step: execute the body once under cond ∧ inv.
        let mut bst = st.clone();
        let mut bpath: Vec<String> = path.clone();
        bpath.push(cond.clone());
        bpath.push(inv_pre.clone());
        let _ = self.exec_stmts(&stmt.then, &mut bst, &mut bpath);
        let mut exit_inv: Option<String> = None;
        if !bst.poisoned {
            let mut p = bpath.clone();
            match self.tx(inv_expr, &mut bst, &mut p) {
                Ok((t, isb, _)) if isb => {
                    self._obligation_with(
                        "invariant",
                        inv_expr,
                        t.clone(),
                        &bpath,
                        format!(
                            "loop invariant may not be preserved by the body: {}",
                            inv_txt
                        ),
                        Some(
                            "strengthen the invariant or fix the body updates"
                                .to_string(),
                        ),
                        bst.asserts.clone(),
                    );
                    exit_inv = Some(t);
                }
                _ => {
                    self.unsupported += 1;
                }
            }
        }
        // Exit: loop-assigned names lose their scalar terms (the
        // loop may run zero times); inv ∧ ¬cond over final-state
        // terms joins the continuation path.
        let then_names = assigned_names_stmts(&stmt.then);
        for nm in &then_names {
            st.scalar.remove(nm);
            st.group_of.remove(nm);
        }
        if let Some(inv_post) = exit_inv {
            let mut p = bpath.clone();
            match self.tx(cond_expr, &mut bst, &mut p) {
                Ok((ct, isb, _)) if isb => {
                    path.push(format!("(and {} (not {}))", inv_post, ct));
                }
                _ => {
                    path.push(inv_post);
                }
            }
        }
        false
    }

    fn _exec_if(&mut self, stmt: &Stmt, st: &mut State, path: &mut Vec<String>) -> bool {
        let cond_expr = match stmt.cond.as_deref() {
            Some(c) => c,
            None => {
                self.unsupported += 1;
                return false;
            }
        };
        let cond = match self.tx(cond_expr, st, path) {
            Ok((c, isb, _)) if isb => c,
            _ => {
                self.unsupported += 1;
                return false;
            }
        };
        let base_asserts: Vec<String> = st.asserts.clone();
        let mut then_st = st.clone();
        let mut else_st = st.clone();
        then_st.ret = None;
        else_st.ret = None;
        then_st.poisoned = false;
        else_st.poisoned = false;
        then_st.pending = Vec::new();
        else_st.pending = Vec::new();

        let mut tpath = path.clone();
        tpath.push(cond.clone());
        let t_flow = self.exec_stmts(&stmt.then, &mut then_st, &mut tpath);
        let e_flow = if stmt.els.is_empty() {
            false
        } else {
            let mut epath = path.clone();
            epath.push(format!("(not {})", cond));
            self.exec_stmts(&stmt.els, &mut else_st, &mut epath)
        };
        let then_ret = then_st.ret.clone();
        let else_ret = else_st.ret.clone();

        if t_flow && e_flow && then_ret.is_some() && else_ret.is_some() {
            st.ret = Some(
                self._merge_ret_vals(&cond, &then_ret.unwrap(), &else_ret.unwrap()),
            );
            // ens context needs both branches' (guarded) assumptions
            let base_set: HashSet<&String> = base_asserts.iter().collect();
            for a in &then_st.asserts {
                if !base_set.contains(a) {
                    st.asserts.push(format!("(=> {} {})", cond, a));
                }
            }
            let not_cond = format!("(not {})", cond);
            for a in &else_st.asserts {
                if !base_set.contains(a) {
                    st.asserts.push(format!("(=> {} {})", not_cond, a));
                }
            }
            return true;
        }
        if t_flow && then_ret.is_some() {
            let (trv, trl) = then_ret.clone().unwrap();
            let base_set: HashSet<&String> = base_asserts.iter().collect();
            let ga: Vec<String> = then_st
                .asserts
                .iter()
                .map(|a| {
                    if base_set.contains(a) {
                        a.clone()
                    } else {
                        format!("(=> {} {})", cond, a)
                    }
                })
                .collect();
            st.pending.push((Some(cond.clone()), trv, trl, ga));
            wrap_pending(&mut else_st, &format!("(not {})", cond));
            path.push(format!("(not {})", cond));
            self._adopt(st, &else_st, Some(&format!("(not {})", cond)), &base_asserts);
            return false;
        }
        if e_flow && else_ret.is_some() {
            let (erv, erl) = else_ret.clone().unwrap();
            let not_cond = format!("(not {})", cond);
            let base_set: HashSet<&String> = base_asserts.iter().collect();
            let ga: Vec<String> = else_st
                .asserts
                .iter()
                .map(|a| {
                    if base_set.contains(a) {
                        a.clone()
                    } else {
                        format!("(=> {} {})", not_cond, a)
                    }
                })
                .collect();
            st.pending.push((Some(not_cond.clone()), erv, erl, ga));
            wrap_pending(&mut then_st, &cond);
            path.push(cond.clone());
            self._adopt(st, &then_st, Some(&cond), &base_asserts);
            return false;
        }
        let merged = self._merge_states(&cond, &then_st, &else_st, &base_asserts);
        self._adopt(st, &merged, None, &base_asserts);
        false
    }

    fn _merge_ret_vals(&self, cond: &str, t: &RetVal, e: &RetVal) -> RetVal {
        let (tv, tl) = t;
        let (ev, el) = e;
        if matches!(tv, Some(RetScalar::Unknown))
            || matches!(ev, Some(RetScalar::Unknown))
        {
            return (Some(RetScalar::Unknown), None);
        }
        if let (Some(RetScalar::Known(tv)), Some(RetScalar::Known(ev))) = (tv, ev) {
            if tv.1 || ev.1 {
                return (
                    Some(RetScalar::Known((
                        format!("(ite {} {} {})", cond, tv.0, ev.0),
                        true,
                        tv.2,
                    ))),
                    None,
                );
            }
            return (
                Some(RetScalar::Known((
                    format!("(ite {} {} {})", cond, tv.0, ev.0),
                    false,
                    tv.2 || ev.2,
                ))),
                None,
            );
        }
        if let (Some(tl), Some(el)) = (tl, el) {
            if self.bv {
                return (Some(RetScalar::Unknown), None);
            }
            return (None, Some(format!("(ite {} {} {})", cond, tl, el)));
        }
        (Some(RetScalar::Unknown), None)
    }

    fn _adopt(
        &self,
        dst: &mut State,
        src: &State,
        guard: Option<&str>,
        base: &[String],
    ) {
        dst.scalar = src.scalar.clone();
        dst.group_of = src.group_of.clone();
        dst.group_len = src.group_len.clone();
        dst.group_ver = src.group_ver.clone();
        dst.elem_memo = src.elem_memo.clone();
        let mut p = dst.pending.clone();
        p.extend(src.pending.iter().cloned());
        dst.pending = p;
        match guard {
            None => dst.asserts = src.asserts.clone(),
            Some(g) => {
                // Post-if code runs only under `guard`: wrap
                // branch-local assumptions so they stay sound.
                let base_set: HashSet<&String> = base.iter().collect();
                dst.asserts = src
                    .asserts
                    .iter()
                    .map(|a| {
                        if base_set.contains(a) {
                            a.clone()
                        } else {
                            format!("(=> {} {})", g, a)
                        }
                    })
                    .collect();
            }
        }
        if src.poisoned {
            dst.poisoned = true;
        }
    }

    fn _merge_states(
        &self,
        cond: &str,
        t: &State,
        e: &State,
        base: &[String],
    ) -> State {
        let mut merged = t.clone();
        // asserts: pre-branch facts stay bare; facts derived on
        // both sides stay bare; branch-local facts get their guard.
        {
            let base_set: HashSet<&String> = base.iter().collect();
            let mut merged_asserts: Vec<String> = Vec::new();
            for a in &t.asserts {
                if base_set.contains(a) || e.asserts.contains(a) {
                    merged_asserts.push(a.clone());
                } else {
                    merged_asserts.push(format!("(=> {} {})", cond, a));
                }
            }
            for a in &e.asserts {
                if base_set.contains(a) || t.asserts.contains(a) {
                    continue;
                }
                merged_asserts.push(format!("(=> (not {}) {})", cond, a));
            }
            merged.asserts = merged_asserts;
        }
        let mut names: Vec<String> = t.scalar.keys().cloned().collect();
        for k in e.scalar.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        for name in &names {
            let tv = t.scalar.get(name).cloned();
            let ev = e.scalar.get(name).cloned();
            if tv == ev {
                if let Some(v) = tv {
                    merged.scalar.insert(name.clone(), v);
                }
                continue;
            }
            match (tv, ev) {
                (Some(tv), Some(ev)) if !tv.1 && !ev.1 => {
                    merged.scalar.insert(
                        name.clone(),
                        (
                            format!("(ite {} {} {})", cond, tv.0, ev.0),
                            false,
                            tv.2 || ev.2,
                        ),
                    );
                    merged.group_of.remove(name);
                }
                (Some(tv), Some(ev)) if tv.1 && ev.1 => {
                    merged.scalar.insert(
                        name.clone(),
                        (format!("(ite {} {} {})", cond, tv.0, ev.0), true, false),
                    );
                    merged.group_of.remove(name);
                }
                _ => {
                    merged.scalar.remove(name);
                    merged.group_of.remove(name);
                }
            }
        }
        let mut gnames: Vec<String> = t.group_of.keys().cloned().collect();
        for k in e.group_of.keys() {
            if !gnames.contains(k) {
                gnames.push(k.clone());
            }
        }
        for name in &gnames {
            let tg = t.group_of.get(name).cloned();
            let eg = e.group_of.get(name).cloned();
            let mut keep = false;
            if let (Some(tg), Some(eg)) = (tg.clone(), eg.clone()) {
                if tg == eg
                    && t.group_len.get(&tg) == e.group_len.get(&eg)
                {
                    merged.group_of.insert(name.clone(), tg.clone());
                    if let Some(l) = t.group_len.get(&tg) {
                        merged.group_len.insert(tg.clone(), l.clone());
                    }
                    let v = t.group_ver.get(&tg).copied().unwrap_or(0);
                    merged.group_ver.insert(tg, v);
                    keep = true;
                }
            }
            if !keep {
                merged.group_of.remove(name);
            }
        }
        let mut pend: Vec<Pending> = Vec::new();
        for (c, rv, rl, ra) in &t.pending {
            let nc = match c {
                Some(c) if !c.is_empty() => Some(format!("(and {} {})", cond, c)),
                _ => Some(cond.to_string()),
            };
            pend.push((nc, rv.clone(), rl.clone(), ra.clone()));
        }
        for (c, rv, rl, ra) in &e.pending {
            let nc = match c {
                Some(c) if !c.is_empty() => {
                    Some(format!("(and (not {}) {})", cond, c))
                }
                _ => Some(format!("(not {})", cond)),
            };
            pend.push((nc, rv.clone(), rl.clone(), ra.clone()));
        }
        merged.pending = pend;
        if t.poisoned || e.poisoned {
            merged.poisoned = true;
        }
        merged
    }
}

fn wrap_pending(st: &mut State, wrapper: &str) {
    let mut out: Vec<Pending> = Vec::with_capacity(st.pending.len());
    for (c, rv, rl, ra) in st.pending.drain(..) {
        let nc = match &c {
            Some(c) if !c.is_empty() => Some(format!("(and {} {})", wrapper, c)),
            _ => Some(wrapper.to_string()),
        };
        out.push((nc, rv, rl, ra));
    }
    st.pending = out;
}

fn expr_text(expr: &Expr) -> String {
    format_expr(expr, 0, 0)
}

fn set_res(sx: &mut SymExec, ret: &RetVal) {
    let (rv, rl) = ret;
    if matches!(rv, Some(RetScalar::Unknown)) {
        sx.res_known = false;
        sx.unsupported += 1;
        return;
    }
    sx.res_known = true;
    if let Some(RetScalar::Known(v)) = rv {
        sx.res = Some(v.clone());
    }
    if let Some(rl) = rl {
        sx.res_len = Some(rl.clone());
    }
}

/// Build obligations for one fn. Returns the populated SymExec.
pub fn run_symexec<'a>(
    decl: &'a FnDef,
    bv: bool,
    total_mode: bool,
    prog: Option<&'a Prog>,
    caller_qname: &'a str,
) -> SymExec<'a> {
    let mut sx = SymExec::new_at(decl, bv, total_mode, prog, caller_qname);
    let mut st = State::default();
    for p in decl.params.clone() {
        sx.declare_param(&p);
        let meta = sx.meta_get(&p.name).cloned().unwrap();
        match meta.kind.as_str() {
            "int" => {
                st.scalar
                    .insert(p.name.clone(), (p.name.clone(), false, meta.signed));
            }
            "bool" => {
                st.scalar.insert(p.name.clone(), (p.name.clone(), true, false));
            }
            "len" => {
                if bv {
                    if let Some(m) = sx.meta_get_mut(&p.name) {
                        m.kind = "other".to_string();
                    }
                } else {
                    let ln = format!("len__{}", p.name);
                    sx.declares
                        .push(format!("(declare-const {} Int)", ln));
                    sx.entry_asserts.push(format!("(>= {} 0)", ln));
                    let gid = sx.new_group(&mut st, ln);
                    st.group_of.insert(p.name.clone(), gid);
                }
            }
            _ => {}
        }
    }
    sx._obl_on = false;
    // old() snapshots (entry assertions tie them to params)
    for (key, inner) in extract_old_args(&decl.enss) {
        // Python: try/except _Unsupported around the whole snapshot,
        // with the bv-group branch counting once then `continue`.
        let vname = if inner.kind == "var" {
            inner.value.as_str().unwrap_or("").to_string()
        } else {
            String::new()
        };
        if inner.kind == "var" && st.group_of.contains_key(&vname) {
            if bv {
                sx.unsupported += 1;
                continue;
            }
            let ov = format!("len__old_{}", vname);
            sx.declares.push(format!("(declare-const {} Int)", ov));
            let gid = st.group_of[&vname].clone();
            let cur = st.group_len.get(&gid).cloned().unwrap_or_default();
            sx.entry_asserts.push(format!("(= {} {})", ov, cur));
            sx.old_map.insert(key, ("len".to_string(), ov));
        } else if inner.kind == "var" && st.scalar.contains_key(&vname) {
            let ov = format!("old__{}", vname);
            let sort = if bv { "(_ BitVec 64)" } else { "Int" };
            sx.declares.push(format!("(declare-const {} {})", ov, sort));
            let cur = st.scalar[&vname].0.clone();
            sx.entry_asserts.push(format!("(= {} {})", ov, cur));
            sx.old_map.insert(key, ("scalar".to_string(), ov));
        } else {
            let mut path: Vec<String> = Vec::new();
            match sx.tx(&inner, &mut st, &mut path) {
                Ok((v, isb, _)) if !isb => {
                    let ov = sx.fresh("old", None);
                    sx.entry_asserts.push(format!("(= {} {})", ov, v));
                    sx.old_map.insert(key, ("scalar".to_string(), ov));
                }
                _ => {
                    sx.unsupported += 1;
                }
            }
        }
    }
    // reqs
    for r in decl.reqs.clone() {
        let mut path: Vec<String> = Vec::new();
        match sx.tx(&r, &mut st, &mut path) {
            Ok((v, isb, _)) if isb => {
                sx.req_asserts.push(v);
            }
            _ => {
                sx.unsupported += 1;
                sx.req_failed = true;
            }
        }
    }
    sx._obl_on = true;
    // body
    let mut path: Vec<String> = Vec::new();
    let flow = sx.exec_stmts(&decl.body, &mut st, &mut path);
    let ret: Option<RetVal> = if flow { st.ret.clone() } else { None };
    if st.poisoned {
        sx.body_failed = true;
    }
    // fold pending one-sided returns + final return
    let mut candidates: Vec<Pending> = st.pending.clone();
    let final_ret = ret.clone();
    if let Some(fr) = &final_ret {
        candidates.push((None, fr.0.clone(), fr.1.clone(), Vec::new()));
    } else if !flow {
        candidates.push((None, Some(RetScalar::Unknown), None, Vec::new()));
    }
    if final_ret.is_some() && st.pending.is_empty() {
        set_res(&mut sx, &final_ret.unwrap());
    } else if !candidates.is_empty() {
        let mut cur: Option<RetVal> = None;
        for (cond, rv, rl, _ra) in candidates.into_iter().rev() {
            if matches!(rv, Some(RetScalar::Unknown)) {
                cur = Some((Some(RetScalar::Unknown), None));
                continue;
            }
            if cur.is_none() {
                cur = Some((rv, rl));
                continue;
            }
            if cond.is_none() {
                cur = Some((rv, rl));
                continue;
            }
            let cond = cond.unwrap();
            let cur_val = cur.clone().unwrap();
            let mut merged_rv: Option<RetScalar> = None;
            let mut merged_rl: Option<String> = None;
            if let (
                Some(RetScalar::Known(rv)),
                Some(RetScalar::Known(cv)),
            ) = (&rv, &cur_val.0)
            {
                if rv.1 || cv.1 {
                    merged_rv = Some(RetScalar::Known((
                        format!("(ite {} {} {})", cond, rv.0, cv.0),
                        true,
                        rv.2,
                    )));
                } else {
                    merged_rv = Some(RetScalar::Known((
                        format!("(ite {} {} {})", cond, rv.0, cv.0),
                        false,
                        rv.2 || cv.2,
                    )));
                }
            } else if rl.is_some() && cur_val.1.is_some() && !sx.bv {
                merged_rl = Some(format!(
                    "(ite {} {} {})",
                    cond,
                    rl.clone().unwrap(),
                    cur_val.1.clone().unwrap()
                ));
            } else {
                merged_rv = Some(RetScalar::Unknown);
            }
            cur = Some((merged_rv, merged_rl));
        }
        if let Some(cur) = &cur {
            set_res(&mut sx, cur);
        }
    }
    // ens obligations (need body results; skip when req modelling failed)
    if !decl.enss.is_empty() && !sx.req_failed {
        let mut est = st.clone();
        // branch-returned paths contribute their guarded assumptions
        // (pending snapshots) alongside the final state's asserts
        for (_c, _rv, _rl, ra) in &st.pending {
            for a in ra {
                if !est.asserts.contains(a) {
                    est.asserts.push(a.clone());
                }
            }
        }
        if sx.res_known {
            if let Some(res) = &sx.res {
                est.scalar.insert("res".to_string(), res.clone());
            }
        }
        if sx.res_known && sx.res_len.is_some() && !bv {
            let rl = sx.res_len.clone().unwrap();
            let gid = sx.new_group(&mut est, rl);
            est.group_of.insert("res".to_string(), gid);
        }
        sx._obl_on = false;
        for e in decl.enss.clone() {
            let mut pth: Vec<String> = Vec::new();
            match sx.tx(&e, &mut est, &mut pth) {
                Ok((goal, isb, _)) if isb => {
                    let snap = est.asserts.clone();
                    sx._obligation_with(
                        "ens",
                        &e,
                        goal,
                        &[],
                        format!("ens unproven: {}", expr_text(&e)),
                        Some(
                            "add a req ruling out the counterexample, or fix the returned value"
                                .to_string(),
                        ),
                        snap,
                    );
                }
                _ => {
                    sx.unsupported += 1;
                }
            }
        }
    }
    sx.final_state = st;
    sx
}

fn counterexample(model: Option<&smt::Model>, sx: &SymExec, bv: bool) -> Json {
    let mut out: Vec<(String, Json)> = Vec::new();
    let model = match model {
        Some(m) if !m.is_empty() => m,
        _ => return Json::Object(out),
    };
    for (name, meta) in &sx.param_meta {
        if meta.kind == "int" {
            if let Some(v) = model.get(name) {
                let mut v = *v;
                if bv && meta.signed && v >= (1i128 << 63) {
                    v -= 1i128 << 64;
                }
                out.push((name.clone(), Json::Int(v)));
            }
        } else if meta.kind == "len" && !bv {
            let ln = format!("len__{}", name);
            if let Some(v) = model.get(&ln) {
                out.push((format!("{}_len", name), Json::Int(*v)));
            }
        } else if meta.kind == "bool" {
            if let Some(v) = model.get(name) {
                out.push((name.clone(), Json::Bool(*v != 0)));
            }
        }
    }
    Json::Object(out)
}

fn query_text(sx: &SymExec, context_asserts: &[String], goal_neg: &str) -> String {
    let mut lines = vec![
        format!("(set-option :timeout {})", smt::TIMEOUT_MS),
        format!(
            "(set-logic {})",
            if sx.bv { "QF_BV" } else { "QF_LIA" }
        ),
    ];
    lines.extend(sx.declares.iter().cloned());
    for a in context_asserts {
        lines.push(format!("(assert {})", a));
    }
    lines.push(format!("(assert {})", goal_neg));
    lines.push("(check-sat)".to_string());
    lines.join("\n") + "\n"
}

fn script_text(sx: &SymExec) -> String {
    let mut lines = vec![format!(
        "(set-logic {})",
        if sx.bv { "QF_BV" } else { "QF_LIA" }
    )];
    lines.extend(sx.declares.iter().cloned());
    for a in sx.entry_asserts.iter().chain(sx.req_asserts.iter()) {
        lines.push(format!("(assert {})", a));
    }
    for ob in &sx.obligations {
        lines.push("(push)".to_string());
        for a in &ob.path {
            lines.push(format!("(assert {})", a));
        }
        for a in &ob.asserts {
            lines.push(format!("(assert {})", a));
        }
        lines.push(format!("(assert (not {}))", ob.goal));
        lines.push("(check-sat)".to_string());
        lines.push("(pop)".to_string());
    }
    lines.join("\n") + "\n"
}

fn solve_obligations(sx: &SymExec, bv: bool) -> Vec<OblResult> {
    let mut results = Vec::new();
    let mut base: Vec<String> = Vec::new();
    base.extend(sx.entry_asserts.iter().cloned());
    base.extend(sx.req_asserts.iter().cloned());
    for ob in &sx.obligations {
        let mut context = base.clone();
        context.extend(ob.path.iter().cloned());
        context.extend(ob.asserts.iter().cloned());
        let text = query_text(sx, &context, &format!("(not {})", ob.goal));
        let (status, model) = smt::solve_query(&text, smt::TIMEOUT_MS);
        let mut entry = OblResult {
            kind: ob.kind.clone(),
            line: ob.line,
            msg: ob.msg.clone(),
            status: status.clone(),
            fix: ob.fix.clone(),
            counterexample: None,
        };
        if status == "refuted" {
            entry.counterexample = Some(counterexample(model.as_ref(), sx, bv));
        }
        results.push(entry);
    }
    results
}

fn aggregate(results: &[OblResult], unsupported: i64) -> &'static str {
    let has = |s: &str| results.iter().any(|r| r.status == s);
    if has("refuted") {
        "refuted"
    } else if has("solver-missing") {
        "solver-missing"
    } else if has("unknown") {
        "unknown"
    } else if unsupported > 0 {
        "unsupported"
    } else if !results.is_empty() {
        "proved"
    } else {
        "skipped"
    }
}

/// `emit_for_fn` result (the Python dict minus the live decl/sx refs,
/// which have no consumers).
pub struct EmitForFn {
    pub symbol: String,
    pub error: Option<String>,
    pub smt: String,
    pub unsupported: i64,
    pub obligations: Vec<Obligation>,
    pub has_goal: bool,
    pub bv: bool,
}

pub fn emit_for_fn(prog: &Prog, qname: &str) -> EmitForFn {
    let decl = prog.fns.get(qname).and_then(|s| s.decl.as_ref());
    let decl = match decl {
        Some(d) => d,
        None => {
            return EmitForFn {
                symbol: qname.to_string(),
                error: Some("not found".to_string()),
                smt: String::new(),
                unsupported: 0,
                obligations: Vec::new(),
                has_goal: false,
                bv: false,
            }
        }
    };
    let attrs: HashMap<&str, &Attr> =
        decl.attrs.iter().map(|a| (a.name.as_str(), a)).collect();
    let bv = match attrs.get("verify") {
        Some(a) => a.args.iter().any(|x| x == "bv"),
        None => false,
    };
    let sx = run_symexec(decl, bv, false, Some(prog), qname);
    EmitForFn {
        symbol: qname.to_string(),
        error: None,
        smt: script_text(&sx),
        unsupported: sx.unsupported,
        has_goal: sx.obligations.iter().any(|o| o.kind == "ens"),
        obligations: sx.obligations.clone(),
        bv,
    }
}

// --------------------------------------------------------------- @total
fn total_dec(attr: &Attr) -> Option<String> {
    let args = &attr.args;
    if let Some(i) = args.iter().position(|a| a == "dec") {
        let mut i = i + 1;
        while i < args.len() && args[i] == "=" {
            i += 1;
        }
        return args.get(i).cloned();
    }
    if args.len() == 1 {
        return Some(args[0].clone());
    }
    None
}

/// Pre-order walk of an expr tree (Python `_walk_nodes` field order:
/// node, then a, b, items, body).
fn walk_expr<'x>(e: &'x Expr, f: &mut dyn FnMut(&'x Expr)) {
    f(e);
    if let Some(a) = &e.a {
        walk_expr(a, f);
    }
    if let Some(b) = &e.b {
        walk_expr(b, f);
    }
    for it in &e.items {
        match it {
            ExprItem::Expr(x) => walk_expr(x, f),
            ExprItem::Pair(x, y) => {
                walk_expr(x, f);
                walk_expr(y, f);
            }
            ExprItem::Case(c) => match &c.payload {
                CasePayload::Expr(x) => walk_expr(x, f),
                CasePayload::Block(stmts) => {
                    for s in stmts {
                        walk_stmt_full(s, f, &mut |_| {});
                    }
                }
            },
        }
    }
    if let Some(body) = &e.body {
        walk_expr(body, f);
    }
}

/// Pre-order walk of a stmt (Python field order: expr, cond, then,
/// els, target, cases). `fs` sees each stmt node; `fe` each expr.
fn walk_stmt_full<'x>(
    s: &'x Stmt,
    fe: &mut dyn FnMut(&'x Expr),
    fs: &mut dyn FnMut(&'x Stmt),
) {
    fs(s);
    if let Some(e) = &s.expr {
        walk_expr(e, fe);
    }
    if let Some(c) = &s.cond {
        walk_expr(c, fe);
    }
    for x in &s.then {
        walk_stmt_full(x, fe, fs);
    }
    for x in &s.els {
        walk_stmt_full(x, fe, fs);
    }
    if let Some(t) = &s.target {
        walk_expr(t, fe);
    }
    for c in &s.cases {
        match &c.payload {
            CasePayload::Expr(x) => walk_expr(x, fe),
            CasePayload::Block(stmts) => {
                for x in stmts {
                    walk_stmt_full(x, fe, fs);
                }
            }
        }
    }
}

fn call_name(expr: &Expr) -> Option<String> {
    let callee = expr.a.as_deref()?;
    if callee.kind == "var" {
        callee.value.as_str().map(|s| s.to_string())
    } else {
        None
    }
}

fn self_calls_in_expr<'x>(expr: &'x Expr, name: &str) -> Vec<&'x Expr> {
    let mut out = Vec::new();
    walk_expr(expr, &mut |n| {
        if n.kind == "call" && call_name(n).as_deref() == Some(name) {
            out.push(n);
        }
    });
    out
}

fn self_calls_in_stmt<'x>(stmt: &'x Stmt, name: &str) -> Vec<&'x Expr> {
    let mut out = Vec::new();
    walk_stmt_full(
        stmt,
        &mut |n| {
            if n.kind == "call" && call_name(n).as_deref() == Some(name) {
                out.push(n);
            }
        },
        &mut |_| {},
    );
    out
}

fn self_calls_in_stmts<'x>(stmts: &'x [Stmt], name: &str) -> Vec<&'x Expr> {
    let mut out = Vec::new();
    for s in stmts {
        out.extend(self_calls_in_stmt(s, name));
    }
    out
}

fn assigned_names_stmts(stmts: &[Stmt]) -> HashSet<String> {
    let mut names = HashSet::new();
    for s in stmts {
        walk_stmt_full(
            s,
            &mut |_| {},
            &mut |n| {
                if n.kind == "let" {
                    names.insert(n.name.clone());
                } else if n.kind == "assign" {
                    if let Some(t) = &n.target {
                        if t.kind == "var" {
                            if let Some(v) = t.value.as_str() {
                                names.insert(v.to_string());
                            }
                        }
                    }
                } else if n.kind == "for" {
                    names.insert(n.var.clone());
                }
            },
        );
    }
    names
}

fn assigned_names_stmt(stmt: &Stmt) -> HashSet<String> {
    assigned_names_stmts(std::slice::from_ref(stmt))
}

fn in_mutual_cycle(prog: &Prog, decl: &FnDef) -> bool {
    let mut graph: HashMap<String, HashSet<String>> = HashMap::new();
    // Deterministic (sorted-qname) iteration; Python uses dict order,
    // which agrees except for cross-module short-name collisions.
    let mut qnames: Vec<&String> = prog.fns.keys().collect();
    qnames.sort();
    for q in qnames {
        let d = match &prog.fns[q].decl {
            Some(d) => d,
            None => continue,
        };
        let mut callees: HashSet<String> = HashSet::new();
        for s in &d.body {
            walk_stmt_full(
                s,
                &mut |n| {
                    if n.kind == "call" {
                        if let Some(cn) = call_name(n) {
                            callees.insert(cn);
                        }
                    }
                },
                &mut |_| {},
            );
        }
        graph.insert(d.name.clone(), callees);
    }
    let start = decl.name.clone();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = graph
        .get(&start)
        .map(|s| {
            s.iter()
                .filter(|c| **c != start)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    while let Some(cur) = stack.pop() {
        if seen.contains(&cur) {
            continue;
        }
        seen.insert(cur.clone());
        if let Some(nexts) = graph.get(&cur).cloned() {
            for nxt in nexts {
                if nxt == start {
                    return true;
                }
                if nxt != cur {
                    stack.push(nxt);
                }
            }
        }
    }
    false
}

fn ascending_bound<'x>(
    cond: Option<&'x Expr>,
    dec_name: &str,
    after_expr: Option<&'x Expr>,
) -> Option<&'x Expr> {
    let cond = cond?;
    if cond.kind != "binop" {
        return None;
    }
    let op = cond.value.as_str().unwrap_or("");
    let a = cond.a.as_deref()?;
    let b = cond.b.as_deref()?;
    let bound = if (op == "<" || op == "<=")
        && a.kind == "var"
        && a.value.as_str() == Some(dec_name)
    {
        Some(b)
    } else if (op == ">" || op == ">=")
        && b.kind == "var"
        && b.value.as_str() == Some(dec_name)
    {
        Some(a)
    } else {
        None
    }?;
    let after_expr = after_expr?;
    if after_expr.kind != "binop" || after_expr.value.as_str() != Some("+") {
        return None;
    }
    let x = after_expr.a.as_deref()?;
    let y = after_expr.b.as_deref()?;
    for (side, other) in [(x, y), (y, x)] {
        if side.kind == "var"
            && side.value.as_str() == Some(dec_name)
            && other.kind == "int"
            && other.value.as_int().unwrap_or(0) > 0
        {
            return Some(bound);
        }
    }
    None
}

pub struct TermInfo {
    pub obligations: Vec<OblResult>,
    pub unsupported: i64,
    pub issues: Vec<String>,
    pub queries: Vec<String>,
    pub status: String,
}

struct TermChecker<'a> {
    sx: SymExec<'a>,
    decl: &'a FnDef,
    dec_name: String,
    dec_index: Option<usize>,
    dec_kind: String, // int | len | local
    out_obligations: Vec<OblResult>,
    out_unsupported: i64,
    out_issues: Vec<String>,
    out_queries: Vec<String>,
}

impl<'a> TermChecker<'a> {
    fn measure(&self, state: &State) -> XResult<String> {
        if self.dec_kind == "len" {
            let gid = match state.group_of.get(&self.dec_name) {
                Some(g) => g.clone(),
                None => return Err(Unsupported),
            };
            match state.group_len.get(&gid) {
                Some(l) => Ok(l.clone()),
                None => Err(Unsupported),
            }
        } else {
            match state.scalar.get(&self.dec_name) {
                Some(hit) => Ok(hit.0.clone()),
                None => Err(Unsupported),
            }
        }
    }

    fn solve_goal(&mut self, goal: &str, line: i64, msg: String, path: &[String]) {
        let mut context: Vec<String> = Vec::new();
        context.extend(self.sx.entry_asserts.iter().cloned());
        context.extend(self.sx.req_asserts.iter().cloned());
        context.extend(path.iter().cloned());
        let text = query_text(&self.sx, &context, &format!("(not {})", goal));
        self.out_queries.push(text.clone());
        let (status, model) = smt::solve_query(&text, smt::TIMEOUT_MS);
        let mut entry = OblResult {
            kind: "termination".to_string(),
            line,
            msg,
            status: status.clone(),
            fix: None,
            counterexample: None,
        };
        if status == "refuted" {
            entry.counterexample =
                Some(counterexample(model.as_ref(), &self.sx, false));
        }
        self.out_obligations.push(entry);
    }

    fn check_call(&mut self, call: &Expr, state: &mut State, path: &[String]) {
        let dec_index = match self.dec_index {
            Some(i) => i,
            None => {
                self.out_unsupported += 1;
                return;
            }
        };
        let args = call.expr_items();
        if dec_index >= args.len() {
            self.out_unsupported += 1;
            return;
        }
        let arg = args[dec_index];
        let before = match self.measure(state) {
            Ok(b) => b,
            Err(_) => {
                self.out_unsupported += 1;
                return;
            }
        };
        // Python passes the live state: tx side-effects (fresh vars,
        // group_len updates from pop/push args) persist.
        let mut pth: Vec<String> = path.to_vec();
        let after_r = if self.dec_kind == "len" {
            self.sx.tx_len(arg, state, &mut pth)
        } else {
            self.sx.tx(arg, state, &mut pth).map(|t| t.0)
        };
        let after = match after_r {
            Ok(a) => a,
            Err(_) => {
                self.out_unsupported += 1;
                return;
            }
        };
        let goal = format!(
            "(and (>= {} 0) (>= {} 0) (< {} {}))",
            before, after, after, before
        );
        self.solve_goal(
            &goal,
            call.span.line as i64,
            format!(
                "@total: recursive call must strictly decrease dec {} and keep it >= 0",
                self.dec_name
            ),
            path,
        );
    }

    fn walk(&mut self, stmts: &[Stmt], state: &mut State, mut path: Vec<String>) {
        // Index loop: Python rebinds `path` (`path = path + [...]`) in
        // the one-sided-return if branches, affecting the rest of
        // this frame only.
        let mut i = 0;
        while i < stmts.len() {
            let stmt = &stmts[i];
            i += 1;
            let k = stmt.kind.as_str();
            let assign_var = k == "assign"
                && matches!(stmt.target.as_deref(), Some(t) if t.kind == "var");
            if k == "let" {
                let r = match stmt.expr.as_deref() {
                    Some(e) => {
                        let mut p = path.clone();
                        self.sx._assign_value(&stmt.name, e, state, &mut p)
                    }
                    None => Err(Unsupported),
                };
                if r.is_err() {
                    self.out_unsupported += 1;
                    let nm = stmt.name.clone();
                    poison(state, &[nm]);
                }
            } else if assign_var {
                let tname = stmt
                    .target
                    .as_deref()
                    .unwrap()
                    .value
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let r = match stmt.expr.as_deref() {
                    Some(e) => {
                        let mut p = path.clone();
                        self.sx._assign_value(&tname, e, state, &mut p)
                    }
                    None => Err(Unsupported),
                };
                if r.is_err() {
                    self.out_unsupported += 1;
                    poison(state, &[tname]);
                }
            } else if k == "ret" || k == "expr" || k == "assert" {
                let calls: Vec<&Expr> = match stmt.expr.as_deref() {
                    Some(e) => self_calls_in_expr(e, &self.decl.name),
                    None => Vec::new(),
                };
                for c in calls {
                    self.check_call(c, state, &path);
                }
            } else if k == "if" {
                let cond = match stmt.cond.as_deref() {
                    Some(ce) => {
                        let mut p = path.clone();
                        match self.sx.tx(ce, state, &mut p) {
                            Ok((c, isb, _)) if isb => Some(c),
                            _ => None,
                        }
                    }
                    None => None,
                };
                let cond = match cond {
                    Some(c) => c,
                    None => {
                        self.out_unsupported += 1;
                        continue;
                    }
                };
                let mut then_st = state.clone();
                let mut else_st = state.clone();
                let mut tp = path.clone();
                tp.push(cond.clone());
                self.walk(&stmt.then, &mut then_st, tp);
                let mut ep = path.clone();
                ep.push(format!("(not {})", cond));
                self.walk(&stmt.els, &mut else_st, ep);
                let then_ret = block_returns(&stmt.then);
                let else_ret = !stmt.els.is_empty() && block_returns(&stmt.els);
                if then_ret && else_ret {
                    return;
                }
                if then_ret {
                    adopt_into(state, &else_st);
                    path.push(format!("(not {})", cond));
                    continue;
                }
                if else_ret {
                    adopt_into(state, &then_st);
                    path.push(cond.clone());
                    continue;
                }
                for nm in state.scalar.keys().cloned().collect::<Vec<_>>() {
                    if then_st.scalar.get(&nm) != else_st.scalar.get(&nm) {
                        state.scalar.remove(&nm);
                    }
                }
                for nm in state.group_of.keys().cloned().collect::<Vec<_>>() {
                    if then_st.group_of.get(&nm) != else_st.group_of.get(&nm) {
                        state.group_of.remove(&nm);
                    }
                }
            } else if k == "while" {
                self.check_loop(stmt, state, &path);
            } else if k == "for" || k == "match" || k == "with" {
                if !self_calls_in_stmt(stmt, &self.decl.name).is_empty() {
                    self.out_unsupported += 1;
                }
                let names: Vec<String> = assigned_names_stmt(stmt).into_iter().collect();
                poison(state, &names);
            } else {
                if !self_calls_in_stmt(stmt, &self.decl.name).is_empty() {
                    self.out_unsupported += 1;
                }
            }
        }
    }

    fn check_loop(&mut self, stmt: &Stmt, state: &mut State, path: &[String]) {
        let then_names: Vec<String> =
            assigned_names_stmts(&stmt.then).into_iter().collect();
        if !self_calls_in_stmts(&stmt.then, &self.decl.name).is_empty() {
            self.out_unsupported += 1;
            poison(state, &then_names);
            return;
        }
        // cond tx + measure, one failure domain (Python try block)
        let cond_before: XResult<(String, String)> = (|| {
            let ce = stmt.cond.as_deref().ok_or(Unsupported)?;
            let mut p = path.to_vec();
            let (c, isb, _) = self.sx.tx(ce, state, &mut p)?;
            if !isb {
                return Err(Unsupported);
            }
            let before = self.measure(state)?;
            Ok((c, before))
        })();
        let (cond, before) = match cond_before {
            Ok(v) => v,
            Err(_) => {
                self.out_unsupported += 1;
                poison(state, &then_names);
                return;
            }
        };
        let mut lst = state.clone();
        let mut after_expr: Option<&Expr> = None;
        let mut assigned_dec = false;
        let mut ok = true;
        for s in &stmt.then {
            if s.kind == "assign"
                && matches!(s.target.as_deref(), Some(t) if t.kind == "var")
            {
                let tname = s
                    .target
                    .as_deref()
                    .unwrap()
                    .value
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let r = match s.expr.as_deref() {
                    Some(e) => {
                        let mut p = path.to_vec();
                        p.push(cond.clone());
                        self.sx._assign_value(&tname, e, &mut lst, &mut p)
                    }
                    None => Err(Unsupported),
                };
                if r.is_err() {
                    self.out_unsupported += 1;
                    ok = false;
                    break;
                }
                if tname == self.dec_name {
                    assigned_dec = true;
                    after_expr = s.expr.as_deref();
                }
            } else if s.kind == "let" {
                let r = match s.expr.as_deref() {
                    Some(e) => {
                        let mut p = path.to_vec();
                        p.push(cond.clone());
                        self.sx._assign_value(&s.name, e, &mut lst, &mut p)
                    }
                    None => Err(Unsupported),
                };
                if r.is_err() {
                    self.out_unsupported += 1;
                    ok = false;
                    break;
                }
            } else if assigned_names_stmt(s).contains(&self.dec_name) {
                self.out_unsupported += 1;
                ok = false;
                break;
            }
        }
        let mut after = String::new();
        if ok {
            match self.measure(&lst) {
                Ok(a) => after = a,
                Err(_) => {
                    self.out_unsupported += 1;
                    ok = false;
                }
            }
        }
        if ok {
            let bound_expr = if self.dec_kind == "int" || self.dec_kind == "local" {
                ascending_bound(stmt.cond.as_deref(), &self.dec_name, after_expr)
            } else {
                None
            };
            let line = stmt.span.line as i64;
            if let Some(be) = bound_expr {
                let mut p = path.to_vec();
                match self.sx.tx(be, state, &mut p) {
                    Ok((bound, _, _)) => {
                        let goal = format!(
                            "(and (> {a} {b}) (>= (- {bd} {a}) 0) (< (- {bd} {a}) (- {bd} {b})))",
                            a = after,
                            b = before,
                            bd = bound
                        );
                        let mut gp = path.to_vec();
                        gp.push(cond.clone());
                        self.solve_goal(
                            &goal,
                            line,
                            format!(
                                "@total: loop counter {} must increase toward its bound every iteration",
                                self.dec_name
                            ),
                            &gp,
                        );
                    }
                    Err(_) => {
                        self.out_unsupported += 1;
                    }
                }
            } else if (self.dec_kind == "int" || self.dec_kind == "local")
                && !assigned_dec
            {
                self.out_unsupported += 1;
            } else {
                let goal = format!(
                    "(and (>= {} 0) (>= {} 0) (< {} {}))",
                    before, after, after, before
                );
                let mut gp = path.to_vec();
                gp.push(cond.clone());
                self.solve_goal(
                    &goal,
                    line,
                    format!(
                        "@total: while loop must strictly decrease dec {} every iteration",
                        self.dec_name
                    ),
                    &gp,
                );
            }
        }
        poison(state, &then_names);
    }
}

fn poison(state: &mut State, names: &[String]) {
    for nm in names {
        state.scalar.remove(nm);
        state.group_of.remove(nm);
    }
}

fn block_returns(stmts: &[Stmt]) -> bool {
    for s in stmts {
        if s.kind == "ret" {
            return true;
        }
        if s.kind == "if"
            && !s.els.is_empty()
            && block_returns(&s.then)
            && block_returns(&s.els)
        {
            return true;
        }
    }
    false
}

fn adopt_into(state: &mut State, src: &State) {
    state.scalar = src.scalar.clone();
    state.group_of = src.group_of.clone();
    state.group_len = src.group_len.clone();
    state.group_ver = src.group_ver.clone();
}

pub fn check_total_termination(
    prog: &Prog,
    decl: &FnDef,
    dec_name: &str,
) -> TermInfo {
    let mut tc = TermChecker {
        sx: SymExec::new(decl, false, false),
        decl,
        dec_name: dec_name.to_string(),
        dec_index: None,
        dec_kind: "int".to_string(),
        out_obligations: Vec::new(),
        out_unsupported: 0,
        out_issues: Vec::new(),
        out_queries: Vec::new(),
    };
    let mut st = State::default();
    for p in decl.params.clone() {
        tc.sx.declare_param(&p);
        let meta = tc.sx.meta_get(&p.name).cloned().unwrap();
        match meta.kind.as_str() {
            "int" => {
                st.scalar
                    .insert(p.name.clone(), (p.name.clone(), false, meta.signed));
            }
            "bool" => {
                st.scalar.insert(p.name.clone(), (p.name.clone(), true, false));
            }
            "len" => {
                let ln = format!("len__{}", p.name);
                tc.sx.declares
                    .push(format!("(declare-const {} Int)", ln));
                tc.sx.entry_asserts.push(format!("(>= {} 0)", ln));
                let gid = tc.sx.new_group(&mut st, ln);
                st.group_of.insert(p.name.clone(), gid);
            }
            _ => {}
        }
    }
    let dec_meta_kind = tc
        .sx
        .meta_get(dec_name)
        .map(|m| m.kind.clone());
    let dec_index = decl
        .params
        .iter()
        .position(|p| p.name == dec_name);
    tc.dec_index = dec_index;
    match dec_meta_kind {
        Some(k) if k == "int" || k == "len" => {
            tc.dec_kind = k;
        }
        _ => {
            let is_local = dec_index.is_none()
                && {
                    let mut found = false;
                    for s in &decl.body {
                        walk_stmt_full(
                            s,
                            &mut |_| {},
                            &mut |n| {
                                if n.kind == "let" && n.name == dec_name {
                                    found = true;
                                }
                            },
                        );
                    }
                    found
                };
            if is_local {
                tc.dec_kind = "local".to_string();
            } else {
                tc.out_issues.push(format!(
                    "E220: @total dec '{}' must name an int/list parameter or a local counter variable",
                    dec_name
                ));
                return TermInfo {
                    obligations: tc.out_obligations,
                    unsupported: tc.out_unsupported,
                    issues: tc.out_issues,
                    queries: tc.out_queries,
                    status: "failed".to_string(),
                };
            }
        }
    }
    for r in decl.reqs.clone() {
        let mut pth: Vec<String> = Vec::new();
        match tc.sx.tx(&r, &mut st, &mut pth) {
            Ok((v, isb, _)) if isb => {
                tc.sx.req_asserts.push(v);
            }
            _ => {
                tc.out_unsupported += 1;
            }
        }
    }
    if in_mutual_cycle(prog, decl) {
        tc.out_unsupported += 1;
        tc.out_issues.push(
            "E221: @total does not support mutual recursion (direct self-calls only)"
                .to_string(),
        );
    }
    let body = decl.body.clone();
    tc.walk(&body, &mut st, Vec::new());
    let status = if !tc.out_issues.is_empty() {
        "failed"
    } else if tc.out_obligations.iter().any(|o| o.status == "refuted") {
        "refuted"
    } else if tc.out_obligations.iter().any(|o| o.status == "solver-missing") {
        "solver-missing"
    } else if tc.out_obligations.iter().any(|o| o.status == "unknown") {
        "unknown"
    } else if tc.out_unsupported > 0 {
        "unsupported"
    } else {
        "proved"
    };
    TermInfo {
        obligations: tc.out_obligations,
        unsupported: tc.out_unsupported,
        issues: tc.out_issues,
        queries: tc.out_queries,
        status: status.to_string(),
    }
}

// ------------------------------------------------------------ program
pub struct ProveEntry {
    pub symbol: String,
    pub status: String,
    pub obligations: usize,
    pub unsupported: i64,
    pub has_goal: bool,
    pub issues: Vec<String>,
    pub smt: String,
    pub detail: Vec<OblResult>,
    pub mode: String,
    pub total: String,
    pub term_obligations: usize,
    /// Tier-1 fuzz fallback payload (E232 -> `prove_program_fuzz`);
    /// `None` on the elision path. Never proof-carrying: the status
    /// is `unproved_fuzz_ok` at best, so cgen keeps its checks.
    pub fuzz: Option<Json>,
}

pub struct EquivOutcome {
    pub old: String,
    pub new: Option<String>,
    pub status: String,
    pub counterexample: Option<Json>,
    pub counterexample_args: Vec<Json>,
    pub unsupported: i64,
}

fn equiv_ref_qname(mod_name: &str, decl: &FnDef) -> Option<String> {
    for a in &decl.attrs {
        if a.name != "equiv" {
            continue;
        }
        let refr = if a.args.len() == 1 {
            a.args[0].clone()
        } else if a.args.len() == 2 {
            format!("{}::{}", a.args[0], a.args[1])
        } else {
            return None;
        };
        return Some(if refr.contains("::") {
            refr
        } else {
            format!("{}::{}", mod_name, refr)
        });
    }
    None
}

fn rename_vars_expr(e: &mut Expr, map: &HashMap<String, String>) {
    if e.kind == "var" {
        let slot = match &mut e.value {
            ExprValue::Name(s) => Some(s),
            ExprValue::Str(s) => Some(s),
            _ => None,
        };
        if let Some(s) = slot {
            if let Some(n) = map.get(s.as_str()) {
                let n = n.clone();
                *s = n;
            }
        }
    }
    if let Some(a) = &mut e.a {
        rename_vars_expr(a, map);
    }
    if let Some(b) = &mut e.b {
        rename_vars_expr(b, map);
    }
    for item in &mut e.items {
        match item {
            ExprItem::Expr(x) => rename_vars_expr(x, map),
            ExprItem::Pair(x, y) => {
                rename_vars_expr(x, map);
                rename_vars_expr(y, map);
            }
            ExprItem::Case(c) => match &mut c.payload {
                CasePayload::Expr(x) => rename_vars_expr(x, map),
                CasePayload::Block(stmts) => {
                    for s in stmts.iter_mut() {
                        rename_vars_stmt(s, map);
                    }
                }
            },
        }
    }
    if let Some(body) = &mut e.body {
        rename_vars_expr(body, map);
    }
}

fn rename_vars_stmt(s: &mut Stmt, map: &HashMap<String, String>) {
    if let Some(x) = &mut s.expr {
        rename_vars_expr(x, map);
    }
    if let Some(x) = &mut s.cond {
        rename_vars_expr(x, map);
    }
    if let Some(x) = &mut s.target {
        rename_vars_expr(x, map);
    }
    for t in &mut s.then {
        rename_vars_stmt(t, map);
    }
    for t in &mut s.els {
        rename_vars_stmt(t, map);
    }
    for c in &mut s.cases {
        match &mut c.payload {
            CasePayload::Expr(x) => rename_vars_expr(x, map),
            CasePayload::Block(stmts) => {
                for t in stmts.iter_mut() {
                    rename_vars_stmt(t, map);
                }
            }
        }
    }
}

fn uniquify_smt_names(
    texts: &[String],
    taken: &std::collections::HashSet<String>,
    keep: &std::collections::HashSet<String>,
) -> Vec<String> {
    fn is_ident(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }
    let mut names: Vec<&String> = taken
        .iter()
        .filter(|n| !keep.contains(*n))
        .collect();
    names.sort();
    texts
        .iter()
        .map(|text| {
            let mut out = text.clone();
            for name in names.iter() {
                let pat: Vec<char> = name.chars().collect();
                if pat.is_empty() {
                    continue;
                }
                let bytes: Vec<char> = out.chars().collect();
                let mut res = String::with_capacity(out.len());
                let mut i = 0;
                while i < bytes.len() {
                    if i + pat.len() <= bytes.len()
                        && bytes[i..i + pat.len()] == pat[..]
                        && (i == 0 || !is_ident(bytes[i - 1]))
                        && (i + pat.len() >= bytes.len()
                            || !is_ident(bytes[i + pat.len()]))
                    {
                        res.extend(pat.iter());
                        res.push_str("__n");
                        i += pat.len();
                    } else {
                        res.push(bytes[i]);
                        i += 1;
                    }
                }
                out = res;
            }
            out
        })
        .collect()
}

/// Tier-2 differential equivalence for one pair (mirrors Python
/// `prove.prove_equiv`): symexec both fns over shared inputs (new
/// fn's params renamed to the old fn's), then ask the solver for a
/// model of (both reqs AND old(x) != new(x)).
pub fn prove_equiv(prog: &Prog, old_q: &str, new_q: &str, bv: bool) -> EquivOutcome {
    let mut out = EquivOutcome {
        old: old_q.to_string(),
        new: Some(new_q.to_string()),
        status: "unknown".to_string(),
        counterexample: None,
        counterexample_args: Vec::new(),
        unsupported: 0,
    };
    if !smt::solver_available() {
        out.status = "solver-missing".to_string();
        return out;
    }
    let old_decl = prog.fns.get(old_q).and_then(|s| s.decl.clone());
    let new_decl = prog.fns.get(new_q).and_then(|s| s.decl.clone());
    let (old_decl, mut nd) = match (old_decl, new_decl) {
        (Some(o), Some(n)) if o.params.len() == n.params.len() => (o, n),
        _ => {
            out.status = "unsupported".to_string();
            return out;
        }
    };
    let mut mapping: HashMap<String, String> = HashMap::new();
    for (op, np) in old_decl.params.iter().zip(nd.params.iter_mut()) {
        mapping.insert(np.name.clone(), op.name.clone());
        np.name = op.name.clone();
    }
    for e in nd.reqs.iter_mut().chain(nd.enss.iter_mut()) {
        rename_vars_expr(e, &mapping);
    }
    for s in nd.body.iter_mut() {
        rename_vars_stmt(s, &mapping);
    }
    let sxo = run_symexec(&old_decl, bv, false, Some(prog), old_q);
    let sxn = run_symexec(&nd, bv, false, Some(prog), new_q);
    out.unsupported = sxo.unsupported + sxn.unsupported;
    let (reso, resn) = match (&sxo.res, &sxn.res) {
        (Some(a), Some(b)) if sxo.res_known && sxn.res_known => (a.clone(), b.clone()),
        _ => {
            out.status = "unsupported".to_string();
            return out;
        }
    };
    if reso.1 != resn.1 || sxo.res_len.is_some() || sxn.res_len.is_some() {
        out.status = "unsupported".to_string();
        return out;
    }
    let mut shared: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &old_decl.params {
        shared.insert(p.name.clone());
        shared.insert(format!("len__{}", p.name));
    }
    let drop_prefixes: Vec<String> = shared
        .iter()
        .map(|p| format!("(declare-const {} ", p))
        .collect();
    let n_declares_raw: Vec<String> = sxn
        .declares
        .iter()
        .filter(|d| !drop_prefixes.iter().any(|p| d.starts_with(p.as_str())))
        .cloned()
        .collect();
    let mut old_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for d in &sxo.declares {
        if let Some(rest) = d.strip_prefix("(declare-const ") {
            if let Some(name) = rest.split_whitespace().next() {
                old_names.insert(name.to_string());
            }
        }
    }
    let n_final: Vec<String> = sxn.final_state().asserts.clone();
    let mut n_texts: Vec<String> = Vec::new();
    n_texts.extend(n_declares_raw.iter().cloned());
    n_texts.extend(sxn.entry_asserts.iter().cloned());
    n_texts.extend(n_final.iter().cloned());
    n_texts.extend(sxn.req_asserts.iter().cloned());
    n_texts = uniquify_smt_names(&n_texts, &old_names, &shared);
    let n_declares = &n_texts[..n_declares_raw.len()];
    let n_entry =
        &n_texts[n_declares_raw.len()..n_declares_raw.len() + sxn.entry_asserts.len()];
    let n_final_u =
        &n_texts[n_declares_raw.len() + sxn.entry_asserts.len()
            ..n_declares_raw.len() + sxn.entry_asserts.len() + n_final.len()];
    let n_req = &n_texts[n_declares_raw.len() + sxn.entry_asserts.len() + n_final.len()..];
    let n_res = uniquify_smt_names(&[resn.0.clone()], &old_names, &shared)[0].clone();
    let mut lines: Vec<String> = vec![
        format!("(set-option :timeout {})", smt::TIMEOUT_MS),
        format!("(set-logic {})", if bv { "QF_BV" } else { "QF_LIA" }),
    ];
    lines.extend(sxo.declares.iter().cloned());
    lines.extend(n_declares.iter().cloned());
    for a in sxo
        .entry_asserts
        .iter()
        .chain(sxo.req_asserts.iter())
        .chain(sxo.final_state().asserts.iter())
        .chain(n_entry.iter())
        .chain(n_final_u.iter())
        .chain(n_req.iter())
    {
        lines.push(format!("(assert {})", a));
    }
    lines.push(format!("(assert (not (= {} {})))", reso.0, n_res));
    lines.push("(check-sat)".to_string());
    let text = lines.join("\n") + "\n";
    let (status, model) = smt::solve_query(&text, smt::TIMEOUT_MS);
    out.status = status.clone();
    if status == "refuted" {
        let cx = counterexample(model.as_ref(), &sxo, bv);
        let mut args: Vec<Json> = Vec::new();
        for p in &old_decl.params {
            args.push(cx.get(&p.name).cloned().unwrap_or(Json::Null));
        }
        out.counterexample_args = args;
        out.counterexample = Some(cx);
    } else if status == "proved" && out.unsupported > 0 {
        out.status = "unsupported".to_string();
    }
    out
}

pub fn proven_results(prog: &Prog) -> Vec<ProveEntry> {
    if !smt::solver_available() {
        return Vec::new();
    }
    prove_program(prog, true)
}


// ------------------------------------------------------- E232 fuzz fallback
/// Executed-case budget for the Tier-1 fallback (mirrors Python).
pub const FUZZ_FALLBACK_ITERATIONS: i64 = 256;

fn fuzz_gen(ty: &Ty, rng: &mut crate::rng::PyRandom, prog: &Prog) -> crate::val::Value {
    // gen_value with wide ints recentered around 0 a third of the
    // time (mirrors Python `_fuzz_gen` / equiv's `equiv_gen`):
    // gen_value's window is anchored at the type's lo bound, so
    // reqs like `x >= 0` on i64 would never be exercised.
    match ty {
        Ty::Int(_, _) => {
            if rng.random() < 0.35 {
                let (lo, hi) = crate::fuzz::bounds(ty);
                return crate::val::Value::Int(rng.randint(-100, 100).clamp(lo, hi));
            }
        }
        Ty::Refined(base, ..) if matches!(**base, Ty::Int(..)) => {
            if rng.random() < 0.35 {
                let (lo, hi) = crate::fuzz::bounds(ty);
                let (nlo, nhi) = (lo.max(-100), hi.min(100));
                if nlo <= nhi {
                    return crate::val::Value::Int(rng.randint(nlo, nhi));
                }
            }
        }
        _ => {}
    }
    crate::fuzz::gen_value(ty, rng, prog, 0)
}

struct FuzzRun {
    ok: bool,
    executed: i64,
    skipped: i64,
    values: Option<Vec<crate::val::Value>>,
    error: Option<String>,
}

fn fuzz_run<'a>(
    prog: &Prog,
    qname: &str,
    decl: &FnDef,
    param_tys: &[Ty],
    make_machine: &dyn Fn(i64) -> crate::machine::Machine<'a>,
) -> FuzzRun {
    // run_prop-shaped loop targeting FUZZ_FALLBACK_ITERATIONS
    // *executed* (req-satisfying) cases within an attempt budget.
    let mut rng = crate::rng::PyRandom::new(0);
    let mut machine = make_machine(0);
    let mut executed: i64 = 0;
    let mut skipped: i64 = 0;
    let mut attempts: i64 = 0;
    while executed < FUZZ_FALLBACK_ITERATIONS && attempts < 8192 {
        attempts += 1;
        let mut args: Vec<crate::val::Value> = Vec::new();
        for i in 0..decl.params.len() {
            let ty = param_tys.get(i).cloned().unwrap_or(Ty::Any);
            args.push(fuzz_gen(&ty, &mut rng, prog));
        }
        let env: Vec<(String, crate::val::Value)> = decl
            .params
            .iter()
            .zip(args.iter())
            .map(|(pr, v)| (pr.name.clone(), v.clone()))
            .collect();
        if !crate::fuzz::reqs_hold(decl, &env, qname) {
            skipped += 1;
            continue;
        }
        executed += 1;
        match machine.call_checked(qname, args.clone()) {
            Ok(_) => {}
            Err(trap) => {
                if trap.code == "E171" && trap.detail_kind_is_req() {
                    executed -= 1;
                    skipped += 1;
                    continue;
                }
                if matches!(trap.code.as_str(), "E901" | "E902" | "E163" | "E903") {
                    // Resource/capability trap (fuel, memory, call
                    // depth): an execution-model artifact, never a
                    // contract counterexample — count as skipped
                    // and keep sampling (e.g. deep-but-terminating
                    // @total recursion).
                    executed -= 1;
                    skipped += 1;
                    continue;
                }
                let counter = crate::fuzz::shrink(
                    make_machine, prog, qname, decl, param_tys, args, &trap,
                );
                return FuzzRun {
                    ok: false,
                    executed,
                    skipped,
                    values: Some(counter),
                    error: Some(format!("{}: {}", trap.code, trap.msg)),
                };
            }
        }
    }
    FuzzRun {
        ok: executed > 0,
        executed,
        skipped,
        values: None,
        error: None,
    }
}

fn fuzz_safety_fallback<'a>(
    prog: &Prog,
    qname: &str,
    decl: &FnDef,
    make_machine: &dyn Fn(i64) -> crate::machine::Machine<'a>,
) -> (Json, Option<Json>, Option<String>) {
    // Tier-1 prop-fuzz fallback after SMT unknown (E232): a found
    // counterexample is a real refutation; a clean run is only
    // ever "unproved_fuzz_ok" (never "proved", so it can never
    // elide checks in cgen — only SMT unsat does that). @total
    // termination is untouched. Returns (payload,
    // counterexample_json_or_None, error).
    let mut bad: Vec<&String> = decl.effects.iter().filter(|e| *e != "IO").collect();
    bad.sort();
    if !bad.is_empty() {
        let reason = format!(
            "unmocked effects: {}",
            bad.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(", ")
        );
        return (
            Json::Object(vec![
                ("skipped".to_string(), Json::Bool(true)),
                ("reason".to_string(), Json::Str(reason)),
            ]),
            None,
            None,
        );
    }
    let sig_params: Vec<&Ty> = prog
        .fns
        .get(qname)
        .map(|sig| sig.params.iter().map(|pp| &pp.1).collect())
        .unwrap_or_default();
    fn supported(ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::Int(..)
                | Ty::Refined(..)
                | Ty::Bool
                | Ty::Str
                | Ty::Bytes
                | Ty::List(_)
                | Ty::Dict(..)
                | Ty::Set(_)
                | Ty::Result(..)
                | Ty::Opt(_)
                | Ty::Enum(..)
                | Ty::Struct(_)
                | Ty::VecT(..)
                | Ty::Float(_)
        )
    }
    if sig_params.iter().any(|t| !supported(t)) {
        return (
            Json::Object(vec![
                ("skipped".to_string(), Json::Bool(true)),
                (
                    "reason".to_string(),
                    Json::Str("unsupported param type for fuzzing".to_string()),
                ),
            ]),
            None,
            None,
        );
    }
    let mut param_tys: Vec<Ty> = sig_params.iter().map(|t| (*t).clone()).collect();
    while param_tys.len() < decl.params.len() {
        param_tys.push(Ty::Any);
    }
    let res = fuzz_run(prog, qname, decl, &param_tys, make_machine);
    let no_inputs = Json::Object(vec![
        ("skipped".to_string(), Json::Bool(true)),
        (
            "reason".to_string(),
            Json::Str("no req-satisfying inputs generated".to_string()),
        ),
        ("cases".to_string(), Json::Int(0)),
    ]);
    if res.ok {
        if res.executed <= 0 {
            return (no_inputs, None, None);
        }
        return (
            Json::Object(vec![
                ("cases".to_string(), Json::Int(res.executed as i128)),
                ("skipped".to_string(), Json::Int(res.skipped as i128)),
                ("passed".to_string(), Json::Bool(true)),
            ]),
            None,
            None,
        );
    }
    if res.executed <= 0 && res.values.is_none() {
        return (no_inputs, None, None);
    }
    let mut cx_pairs: Vec<(String, Json)> = Vec::new();
    if let Some(vals) = &res.values {
        for (i, prm) in decl.params.iter().enumerate() {
            if let Some(v) = vals.get(i) {
                cx_pairs.push((prm.name.clone(), crate::val::to_json(v)));
            }
        }
    }
    (
        Json::Object(vec![
            ("cases".to_string(), Json::Int(res.executed as i128)),
            ("skipped".to_string(), Json::Int(res.skipped as i128)),
            ("passed".to_string(), Json::Bool(false)),
        ]),
        Some(Json::Object(cx_pairs)),
        Some(res.error.unwrap_or_else(|| "fuzz counterexample".to_string())),
    )
}

/// `prove_program` + Tier-1 fuzz fallback on `unknown` (E232)
/// entries. Elision callers must use plain `prove_program` —
/// fuzzing never proves anything.
pub fn prove_program_fuzz<'a>(
    prog: &'a Prog,
    only_marked: bool,
    make_machine: &dyn Fn(i64) -> crate::machine::Machine<'a>,
) -> Vec<ProveEntry> {
    let mut results = prove_program(prog, only_marked);
    for entry in results.iter_mut() {
        if entry.status != "unknown" {
            continue;
        }
        let decl = match prog
            .fns
            .get(&entry.symbol)
            .and_then(|s| s.decl.as_ref())
        {
            Some(d) => d,
            None => continue,
        };
        let (payload, cx, err) = fuzz_safety_fallback(prog, &entry.symbol, decl, make_machine);
        if let Some(cxj) = cx {
            entry.status = "refuted".to_string();
            entry.fuzz = Some(payload);
            entry.detail.push(OblResult {
                kind: "fuzz".to_string(),
                line: 0,
                msg: format!(
                    "Tier-1 fuzz counterexample (after E232): {}",
                    err.as_deref().unwrap_or("fuzz counterexample")
                ),
                status: "refuted".to_string(),
                fix: None,
                counterexample: Some(cxj),
            });
            entry.obligations = entry.detail.len();
        } else {
            let passed = matches!(&payload, Json::Object(pairs) if pairs.iter().any(|(k, v)| k == "passed" && *v == Json::Bool(true)));
            entry.fuzz = Some(payload);
            if passed {
                entry.status = "unproved_fuzz_ok".to_string();
            }
        }
    }
    results
}

pub fn prove_program(prog: &Prog, only_marked: bool) -> Vec<ProveEntry> {
    let mut results = Vec::new();
    let mut qnames: Vec<String> = prog.fns.keys().cloned().collect();
    qnames.sort();
    for qname in qnames {
        let decl = match prog.fns.get(&qname).and_then(|s| s.decl.as_ref()) {
            Some(d) => d,
            None => continue,
        };
        let decl = decl.clone();
        let attrs: HashMap<&str, &Attr> =
            decl.attrs.iter().map(|a| (a.name.as_str(), a)).collect();
        let is_verify = attrs.contains_key("verify");
        let is_total = attrs.contains_key("total");
        let is_equiv = attrs.contains_key("equiv");
        if only_marked && !is_verify && !is_total && !is_equiv {
            continue;
        }
        let mut issues: Vec<String> = Vec::new();
        let mut term_info: Option<TermInfo> = None;
        if is_total {
            let dec_name = total_dec(attrs["total"]);
            match dec_name {
                None => {
                    issues.push(
                        "E220: @total without decreasing variant (dec ...)"
                            .to_string(),
                    );
                }
                Some(dn) => {
                    let ti = check_total_termination(prog, &decl, &dn);
                    issues.extend(ti.issues.iter().cloned());
                    term_info = Some(ti);
                }
            }
        }
        let mut entry = ProveEntry {
            symbol: qname.clone(),
            status: "skipped".to_string(),
            obligations: 0,
            unsupported: 0,
            has_goal: false,
            issues: issues.clone(),
            smt: String::new(),
            detail: Vec::new(),
            mode: "int".to_string(),
            total: term_info
                .as_ref()
                .map(|t| t.status.clone())
                .unwrap_or_else(|| "skipped".to_string()),
            term_obligations: term_info
                .as_ref()
                .map(|t| t.obligations.len())
                .unwrap_or(0),
            fuzz: None,
        };
        if is_verify || is_total {
            let bv = is_verify
                && attrs
                    .get("verify")
                    .map(|a| a.args.iter().any(|x| x == "bv"))
                    .unwrap_or(false);
            let sx = run_symexec(&decl, bv, is_total, Some(prog), &qname);
            entry.mode = if bv { "bv" } else { "int" }.to_string();
            entry.smt = script_text(&sx);
            if let Some(ti) = &term_info {
                if !ti.queries.is_empty() {
                    entry.smt.push_str("\n;; @total termination\n");
                    entry.smt.push_str(&ti.queries.join("\n"));
                }
            }
            let unsupported = sx.unsupported
                + term_info.as_ref().map(|t| t.unsupported).unwrap_or(0);
            entry.unsupported = unsupported;
            entry.has_goal = sx.obligations.iter().any(|o| o.kind == "ens");
            let mut detail = solve_obligations(&sx, bv);
            if let Some(ti) = &term_info {
                let mut all = ti.obligations.clone();
                all.extend(detail);
                detail = all;
            }
            entry.obligations = detail.len();
            entry.status = aggregate(&detail, unsupported).to_string();
            entry.detail = detail;
            if !issues.is_empty() {
                entry.status = "failed".to_string();
            }
        } else if !issues.is_empty() {
            entry.status = "failed".to_string();
        }
        if is_equiv {
            let mod_name = qname.split("::").next().unwrap_or("");
            let ref_q = equiv_ref_qname(mod_name, &decl);
            let bv_eq = is_verify
                && attrs
                    .get("verify")
                    .map(|a| a.args.iter().any(|x| x == "bv"))
                    .unwrap_or(false);
            let eq = match &ref_q {
                Some(rq) => prove_equiv(prog, &qname, rq, bv_eq),
                None => EquivOutcome {
                    old: qname.clone(),
                    new: None,
                    status: "unsupported".to_string(),
                    counterexample: None,
                    counterexample_args: Vec::new(),
                    unsupported: 0,
                },
            };
            entry.unsupported += eq.unsupported;
            let status_eq = eq.status.clone();
            entry.detail.push(OblResult {
                kind: "equiv".to_string(),
                line: decl.span.line as i64,
                msg: format!(
                    "equivalent to {}",
                    ref_q.as_deref().unwrap_or("None")
                ),
                status: eq.status.clone(),
                fix: None,
                counterexample: eq.counterexample.clone(),
            });
            entry.obligations = entry.detail.len();
            if entry.status != "failed" {
                let mut agg = aggregate(&entry.detail, entry.unsupported).to_string();
                if agg == "proved" && status_eq == "unsupported" {
                    agg = "unsupported".to_string();
                }
                entry.status = agg;
            }
        }
        results.push(entry);
    }
    results
}
