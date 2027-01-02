//! Per-symbol RIR cache keys — Rust twin of the derivation in
//! `src/rift/cli.py`; keep the two byte-identical so both engines
//! share `.rift/cache/shard_<hh>.json` entries (256 shards).
//!
//! Each top-level fn gets one entry keyed by
//!   hash("rir-v13|<sym>|<own>|<dep>=<hash>|...")
//! where `<own>` is the canonical formatted-text hash of the whole
//! item (body included) and each `<dep>=<hash>` pair names a
//! referenced symbol with its *interface* hash: for fns, the
//! bodyless header (params, return, effects, contracts, attrs)
//! plus the checker's resolved `FnSig` (canonicalised types with
//! type-var ids renumbered) plus the definitions of types named
//! in the textual signature; for types/enums, the full formatted
//! definition.
//!
//! Dependency edges are a token superset: every identifier in the
//! fn (AST walk + formatted text + resolved-signature type names)
//! resolves to *all* same-short-name fns/types in the program, so
//! an edit invalidates every entry that could observe it — a
//! body-only edit rebuilds only its own entry, while interface
//! or type-definition edits rebuild all (transitive) users.

use std::collections::{BTreeSet, HashMap, HashSet};

use rift_core::ast::{
    CasePayload, Expr, ExprItem, ExprValue, FnDef, Item, MatchCase, Pattern, Stmt,
};
use rift_core::fmt::{format_item, format_type};
use rift_core::hash::content_hash;
use rift_core::types::{Checker, FnSig, Ty};

use crate::CACHE_VERSION;

pub struct DeclPlan {
    pub mod_name: String,
    pub decl: FnDef,
    pub sym: String,
    /// `"<sym>=<own-hash>"` — the legacy per-item marker key.
    pub item_key: String,
    pub key: String,
}

pub struct CachePlan {
    pub decls: Vec<DeclPlan>,
    /// Ambiguous program shape (duplicate definitions, missing
    /// FnSig): serve nothing, full-lower, write nothing.
    pub dirty: bool,
}

// ------------------------------------------------------------ tokens

fn push_segments(text: &str, out: &mut BTreeSet<String>) {
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
}

fn expr_tokens(e: &Expr, out: &mut BTreeSet<String>) {
    match &e.value {
        ExprValue::Name(s) | ExprValue::Op(s) => push_segments(s, out),
        _ => {}
    }
    for a in &e.args {
        push_segments(a, out);
    }
    if let Some(a) = &e.a {
        expr_tokens(a, out);
    }
    if let Some(b) = &e.b {
        expr_tokens(b, out);
    }
    for it in &e.items {
        match it {
            ExprItem::Expr(x) => expr_tokens(x, out),
            ExprItem::Pair(x, y) => {
                expr_tokens(x, out);
                expr_tokens(y, out);
            }
            ExprItem::Case(c) => case_tokens(c, out),
        }
    }
    for p in &e.params {
        out.insert(p.name.clone());
        if let Some(ty) = &p.ty {
            push_segments(&format_type(Some(ty)), out);
        }
    }
    if let Some(body) = &e.body {
        expr_tokens(body, out);
    }
}

fn pattern_tokens(p: &Pattern, out: &mut BTreeSet<String>) {
    if let ExprValue::Name(s) = &p.value {
        push_segments(s, out);
    }
    for a in &p.args {
        pattern_tokens(a, out);
    }
}

fn case_tokens(c: &MatchCase, out: &mut BTreeSet<String>) {
    pattern_tokens(&c.pattern, out);
    match &c.payload {
        CasePayload::Expr(e) => expr_tokens(e, out),
        CasePayload::Block(stmts) => {
            for s in stmts {
                stmt_tokens(s, out);
            }
        }
    }
}

fn stmt_tokens(s: &Stmt, out: &mut BTreeSet<String>) {
    if !s.name.is_empty() {
        push_segments(&s.name, out);
    }
    if let Some(ty) = &s.ty {
        push_segments(&format_type(Some(ty)), out);
    }
    if let Some(e) = &s.expr {
        expr_tokens(e, out);
    }
    if let Some(e) = &s.cond {
        expr_tokens(e, out);
    }
    if let Some(e) = &s.target {
        expr_tokens(e, out);
    }
    for t in &s.then {
        stmt_tokens(t, out);
    }
    for t in &s.els {
        stmt_tokens(t, out);
    }
    for c in &s.cases {
        case_tokens(c, out);
    }
}

fn fn_tokens(decl: &FnDef, out: &mut BTreeSet<String>) {
    out.insert(decl.name.clone());
    for p in &decl.params {
        out.insert(p.name.clone());
        if let Some(ty) = &p.ty {
            push_segments(&format_type(Some(ty)), out);
        }
        for a in &p.attrs {
            out.insert(a.name.clone());
            for t in &a.args {
                push_segments(t, out);
            }
        }
    }
    if let Some(ty) = &decl.ret {
        push_segments(&format_type(Some(ty)), out);
    }
    if let Some(ty) = &decl.err_ty {
        push_segments(&format_type(Some(ty)), out);
    }
    for a in &decl.attrs {
        out.insert(a.name.clone());
        for t in &a.args {
            push_segments(t, out);
        }
    }
    for e in &decl.reqs {
        expr_tokens(e, out);
    }
    for e in &decl.enss {
        expr_tokens(e, out);
    }
    for s in &decl.body {
        stmt_tokens(s, out);
    }
}

/// Type names occurring in a resolved checker type (inferred
/// types may name types the AST never mentions).
fn ty_names(ty: &Ty, out: &mut BTreeSet<String>) {
    match ty {
        Ty::Struct(n) | Ty::Enum(n, _) => {
            out.insert(n.clone());
        }
        Ty::Refined(b, _, _, n) => {
            if !n.is_empty() {
                let n = n.clone();
                out.insert(n);
            }
            ty_names(b, out);
        }
        Ty::List(e) | Ty::Opt(e) | Ty::Set(e) | Ty::VecT(e, _) | Ty::Mutex(e, _)
        | Ty::Task(e, _) => ty_names(e, out),
        Ty::Fn(ps, r) => {
            for p in ps {
                ty_names(p, out);
            }
            ty_names(r, out);
        }
        Ty::Dict(k, v) | Ty::Result(k, v) => {
            ty_names(k, out);
            ty_names(v, out);
        }
        _ => {}
    }
}

// ------------------------------------------------------- canonical Ty
// Byte-identical twin of `_ty_canon` in src/rift/cli.py.

fn ty_canon(ty: &Ty, vars: &mut HashMap<u32, u32>) -> String {
    match ty {
        Ty::Int(signed, bits) => format!("{}{}", if *signed { "i" } else { "u" }, bits),
        Ty::Float(bits) => format!("f{}", bits),
        Ty::Bool => "bool".to_string(),
        Ty::Str => "str".to_string(),
        Ty::Bytes => "bytes".to_string(),
        Ty::Void => "void".to_string(),
        Ty::Any => "any".to_string(),
        Ty::Ptr => "ptr".to_string(),
        Ty::Var(id) => {
            let n = match vars.get(id) {
                Some(&n) => n,
                None => {
                    let n = vars.len() as u32;
                    vars.insert(*id, n);
                    n
                }
            };
            format!("'t{}", n)
        }
        Ty::List(e) => format!("[{}]", ty_canon(e, vars)),
        Ty::Opt(e) => format!("{}?", ty_canon(e, vars)),
        Ty::Struct(n) => format!("struct:{}", n),
        Ty::Enum(n, vs) => format!("enum:{}({})", n, vs.join(",")),
        Ty::Refined(b, (lo, hi), ml, n) => {
            format!("ref:{}@{}..{}#{}#{}", ty_canon(b, vars), lo, hi, ml, n)
        }
        Ty::VecT(e, n) => format!("vec[{},{}]", ty_canon(e, vars), n),
        Ty::Mutex(e, l) => format!("mutex[{},{}]", ty_canon(e, vars), l),
        Ty::Task(e, effs) => format!("task[{};{}]", ty_canon(e, vars), effs.join(",")),
        Ty::Fn(ps, r) => format!(
            "fn({})->{}",
            ps.iter()
                .map(|p| ty_canon(p, vars))
                .collect::<Vec<_>>()
                .join(","),
            ty_canon(r, vars)
        ),
        Ty::Dict(k, v) => format!("map[{},{}]", ty_canon(k, vars), ty_canon(v, vars)),
        Ty::Set(e) => format!("set[{}]", ty_canon(e, vars)),
        Ty::Result(t, e) => format!("result[{},{}]", ty_canon(t, vars), ty_canon(e, vars)),
    }
}

fn sig_canon(sig: &FnSig) -> String {
    let mut vars: HashMap<u32, u32> = HashMap::new();
    let ps: Vec<String> = sig
        .params
        .iter()
        .map(|(name, ty, own, secret)| {
            format!(
                "{}:{}:{}:{}",
                name,
                ty_canon(ty, &mut vars),
                own,
                if *secret { 1 } else { 0 }
            )
        })
        .collect();
    let mut s = ps.join(",");
    s.push_str("->");
    s.push_str(&ty_canon(&sig.ret, &mut vars));
    s.push_str("|err:");
    if let Some(et) = &sig.err_ty {
        s.push_str(&ty_canon(et, &mut vars));
    }
    s.push_str("|eff:");
    s.push_str(&sig.effects.iter().cloned().collect::<Vec<_>>().join(","));
    s.push_str("|own:");
    s.push_str(&sig.ret_own);
    s
}

// ---------------------------------------------------------------- plan

fn iface_hash(
    checker: &Checker,
    decl: &FnDef,
    sym: &str,
    type_hash: &HashMap<String, String>,
    short_types: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let sig = checker.prog.fns.get(sym)?;
    let mut header = decl.clone();
    header.body = Vec::new();
    let mut input = format_item(&Item::Fn(header));
    input.push_str("|sig:");
    input.push_str(&sig_canon(sig));
    let mut toks: BTreeSet<String> = BTreeSet::new();
    for p in &decl.params {
        if let Some(ty) = &p.ty {
            push_segments(&format_type(Some(ty)), &mut toks);
        }
    }
    if let Some(ty) = &decl.ret {
        push_segments(&format_type(Some(ty)), &mut toks);
    }
    if let Some(ty) = &decl.err_ty {
        push_segments(&format_type(Some(ty)), &mut toks);
    }
    let mut th: Vec<String> = Vec::new();
    for t in &toks {
        if let Some(qs) = short_types.get(t) {
            for q in qs {
                th.push(type_hash[q].clone());
            }
        }
    }
    th.sort();
    input.push_str("|ty:");
    input.push_str(&th.join("|"));
    Some(content_hash(&input))
}

pub fn build_plan(checker: &Checker) -> CachePlan {
    let prog = &checker.prog;
    let mut dirty = false;

    let mut type_hash: HashMap<String, String> = HashMap::new();
    let mut short_types: HashMap<String, Vec<String>> = HashMap::new();
    let mut raw: Vec<(String, FnDef, String, String)> = Vec::new(); // mod, decl, sym, own
    let mut seen_syms: HashSet<String> = HashSet::new();

    for (mod_name, f) in &prog.modules {
        for item in &f.items {
            match item {
                Item::Type(t) => {
                    let q = format!("{}::{}", mod_name, t.name);
                    if type_hash.contains_key(&q) {
                        dirty = true;
                    }
                    type_hash.insert(q.clone(), content_hash(&format_item(item)));
                    short_types.entry(t.name.clone()).or_default().push(q);
                }
                Item::Enum(e) => {
                    let q = format!("{}::{}", mod_name, e.name);
                    if type_hash.contains_key(&q) {
                        dirty = true;
                    }
                    type_hash.insert(q.clone(), content_hash(&format_item(item)));
                    short_types.entry(e.name.clone()).or_default().push(q);
                }
                Item::Fn(fd) => {
                    let sym = format!("{}::{}", mod_name, fd.name);
                    if !seen_syms.insert(sym.clone()) {
                        dirty = true;
                    }
                    let own = content_hash(&format_item(item));
                    raw.push((mod_name.clone(), fd.clone(), sym, own));
                }
            }
        }
    }

    let mut short_fns: HashMap<String, Vec<String>> = HashMap::new();
    for (_, fd, sym, _) in &raw {
        short_fns.entry(fd.name.clone()).or_default().push(sym.clone());
    }

    // Interface hashes (memoised per symbol).
    let mut ifaces: HashMap<String, String> = HashMap::new();
    for (_, fd, sym, _) in &raw {
        match iface_hash(checker, fd, sym, &type_hash, &short_types) {
            Some(h) => {
                ifaces.insert(sym.clone(), h);
            }
            None => {
                dirty = true;
                ifaces.insert(sym.clone(), String::new());
            }
        }
    }

    let mut decls: Vec<DeclPlan> = Vec::new();
    for (mod_name, fd, sym, own) in &raw {
        let mut tokens: BTreeSet<String> = BTreeSet::new();
        fn_tokens(fd, &mut tokens);
        push_segments(&format_item(&Item::Fn(fd.clone())), &mut tokens);
        if let Some(sig) = prog.fns.get(sym) {
            for (_, ty, _, _) in &sig.params {
                ty_names(ty, &mut tokens);
            }
            ty_names(&sig.ret, &mut tokens);
            if let Some(et) = &sig.err_ty {
                ty_names(et, &mut tokens);
            }
        }
        let mut deps: BTreeSet<String> = BTreeSet::new();
        for t in &tokens {
            if let Some(qs) = short_fns.get(t) {
                for q in qs {
                    if q != sym {
                        deps.insert(format!("fn:{}={}", q, ifaces[q]));
                    }
                }
            }
            if let Some(qs) = short_types.get(t) {
                for q in qs {
                    deps.insert(format!("ty:{}={}", q, type_hash[q]));
                }
            }
        }
        let key = content_hash(&format!(
            "{}|{}|{}|{}",
            CACHE_VERSION,
            sym,
            own,
            deps.iter().cloned().collect::<Vec<_>>().join("|")
        ));
        decls.push(DeclPlan {
            mod_name: mod_name.clone(),
            decl: fd.clone(),
            sym: sym.clone(),
            item_key: format!("{}={}", sym, own),
            key,
        });
    }

    CachePlan { decls, dirty }
}

/// Per-decl entry keys in lowering order. The native-binary cache
/// tag hashes these (sorted) so any interface/type change that
/// can alter RIR also re-links the binary.
pub fn fn_cache_keys(checker: &Checker) -> Vec<String> {
    build_plan(checker).decls.iter().map(|d| d.key.clone()).collect()
}
