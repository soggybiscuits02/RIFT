//! `rift mutate`: AST-guided mutation testing — transcription of
//! `src/rift/mutate.py` (collect_mutants / _run_suite /
//! run_mutation) onto the Rust interpreter.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use rift_core::ast::{CasePayload, Expr, ExprItem, FileAst, FnDef, Item, Pattern, Stmt};
use rift_core::diag::Diagnostic;
use rift_core::json::Json;
use rift_core::loader::{discover_files, DiscoveredFile};
use rift_core::parser::parse_source;
use rift_core::types::{prepare_program, Checker, Prog, Ty};

use crate::fuzz;
use crate::machine::Machine;
use crate::runtime::Ctx;

pub enum MutError {
    /// Python KeyError(arg) — str(e) is the repr of the arg.
    Key(String),
    /// Python ValueError(msg).
    Value(String),
}

pub struct Mutant {
    pub start: usize,
    pub end: usize,
    pub repl: String,
    pub orig: String,
    pub op: String,
    pub line: i64,
}

const OP_SWAPS: [(&str, &str); 11] = [
    ("<", "<="),
    ("<=", "<"),
    (">", ">="),
    (">=", ">"),
    ("==", "!="),
    ("!=", "=="),
    ("+", "-"),
    ("-", "+"),
    ("*", "+"),
    ("and", "or"),
    ("or", "and"),
];

/// Python `int(text)` acceptance: optional sign, ASCII digits with
/// single underscores between them (leading zeros ok).
pub fn py_int_parse(text: &str) -> Option<i128> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if rest.is_empty() {
        return None;
    }
    // underscores only between digits, no leading/trailing/double
    let bytes = rest.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'_' {
            if i == 0 || i + 1 >= bytes.len() {
                return None;
            }
            if !bytes[i - 1].is_ascii_digit() || !bytes[i + 1].is_ascii_digit() {
                return None;
            }
        } else if !b.is_ascii_digit() {
            return None;
        }
    }
    let digits: String = rest.chars().filter(|c| *c != '_').collect();
    match digits.parse::<i128>() {
        Ok(v) => Some(if neg { -v } else { v }),
        Err(_) => None,
    }
}

fn walk_expr(e: &Expr, out: &mut Vec<WalkNode>) {
    out.push(WalkNode {
        kind: e.kind.clone(),
        value: e.value.as_str().map(|s| s.to_string()),
        span: e.span,
    });
    if let Some(a) = &e.a {
        walk_expr(a, out);
    }
    if let Some(b) = &e.b {
        walk_expr(b, out);
    }
    if let Some(body) = &e.body {
        walk_expr(body, out);
    }
    for item in &e.items {
        match item {
            ExprItem::Expr(x) => walk_expr(x, out),
            ExprItem::Pair(x, y) => {
                walk_expr(x, out);
                walk_expr(y, out);
            }
            ExprItem::Case(mc) => walk_case(mc, out),
        }
    }
}

fn walk_pattern(p: &Pattern, out: &mut Vec<WalkNode>) {
    out.push(WalkNode {
        kind: p.kind.clone(),
        value: p.value.as_str().map(|s| s.to_string()),
        span: p.span,
    });
}

fn walk_case(mc: &rift_core::ast::MatchCase, out: &mut Vec<WalkNode>) {
    walk_pattern(&mc.pattern, out);
    match &mc.payload {
        CasePayload::Expr(e) => walk_expr(e, out),
        CasePayload::Block(stmts) => {
            for s in stmts {
                walk_stmt(s, out);
            }
        }
    }
}

fn walk_stmt(s: &Stmt, out: &mut Vec<WalkNode>) {
    out.push(WalkNode {
        kind: s.kind.clone(),
        value: None,
        span: s.span,
    });
    if let Some(e) = &s.expr {
        walk_expr(e, out);
    }
    if let Some(e) = &s.cond {
        walk_expr(e, out);
    }
    if let Some(e) = &s.target {
        walk_expr(e, out);
    }
    for x in &s.then {
        walk_stmt(x, out);
    }
    for x in &s.els {
        walk_stmt(x, out);
    }
    for c in &s.cases {
        walk_case(c, out);
    }
}

struct WalkNode {
    kind: String,
    value: Option<String>,
    span: rift_core::Span,
}

/// `mutate.collect_mutants`
pub fn collect_mutants(src: &str, decl: &FnDef) -> Vec<Mutant> {
    let bsrc = src.as_bytes();
    let mut nodes: Vec<WalkNode> = Vec::new();
    for e in &decl.reqs {
        walk_expr(e, &mut nodes);
    }
    for e in &decl.enss {
        walk_expr(e, &mut nodes);
    }
    for s in &decl.body {
        walk_stmt(s, &mut nodes);
    }
    let mut out: Vec<Mutant> = Vec::new();
    let text_at = |start: usize, end: usize| -> String {
        String::from_utf8_lossy(&bsrc[start.min(bsrc.len())..end.min(bsrc.len())]).into_owned()
    };
    for node in &nodes {
        let (start, end) = (node.span.start as usize, node.span.end as usize);
        if node.kind == "binop" {
            if let Some(v) = &node.value {
                if let Some(want) = OP_SWAPS.iter().find(|(k, _)| k == v).map(|(_, w)| *w) {
                    if text_at(start, end) == *v {
                        out.push(Mutant {
                            start,
                            end,
                            repl: want.to_string(),
                            orig: text_at(start, end),
                            op: format!("{}->{}", v, want),
                            line: node.span.line as i64,
                        });
                    }
                }
            }
        } else if node.kind == "unop" && node.value.as_deref() == Some("!") {
            out.push(Mutant {
                start,
                end,
                repl: String::new(),
                orig: text_at(start, end),
                op: "!-remove".to_string(),
                line: node.span.line as i64,
            });
        } else if node.kind == "int" {
            let orig = text_at(start, end);
            let v = match py_int_parse(&orig) {
                Some(v) => v,
                None => continue,
            };
            out.push(Mutant {
                start,
                end,
                repl: (v + 1).to_string(),
                orig: orig.clone(),
                op: "int+1".to_string(),
                line: node.span.line as i64,
            });
            out.push(Mutant {
                start,
                end,
                repl: (v - 1).to_string(),
                orig,
                op: "int-1".to_string(),
                line: node.span.line as i64,
            });
        }
    }
    out.sort_by(|a, b| (a.start, &a.op).cmp(&(b.start, &b.op)));
    let mut seen: Vec<(usize, usize, String)> = Vec::new();
    let mut uniq: Vec<Mutant> = Vec::new();
    for m in out {
        let key = (m.start, m.end, m.repl.clone());
        if !seen.contains(&key) {
            seen.push(key);
            uniq.push(m);
        }
    }
    uniq
}

pub struct LoadedModules {
    pub checker: Checker,
    pub files: Vec<DiscoveredFile>,
    pub diags: Vec<Diagnostic>,
}

/// `mutate._load_modules`
pub fn load_modules(
    target: &str,
    overrides: &HashMap<String, String>,
) -> Result<LoadedModules, MutError> {
    let discovered = discover_files(target).map_err(MutError::Value)?;
    let mut modules: Vec<(String, FileAst)> = Vec::new();
    let mut out_files: Vec<DiscoveredFile> = Vec::new();
    for entry in discovered {
        let src = override_for(overrides, &entry).unwrap_or_else(|| entry.source.clone());
        let mut entry2 = entry.clone();
        entry2.source = src.clone();
        out_files.push(entry2);
        let fast = parse_source(&src, &entry.module, &entry.display).map_err(|e| {
            let sp = e.span();
            MutError::Value(format!(
                "{}:{}:{}: {} {}",
                entry.display,
                sp.line,
                sp.col,
                e.code(),
                e.msg()
            ))
        })?;
        match modules.iter_mut().find(|(m, _)| *m == entry.module) {
            Some((_, existing)) => {
                existing.imports.extend(fast.imports);
                existing.items.extend(fast.items);
            }
            None => modules.push((entry.module.clone(), fast)),
        }
    }
    let mut checker = prepare_program(&mut modules);
    let diags = checker.check_program();
    Ok(LoadedModules {
        checker,
        files: out_files,
        diags,
    })
}

fn override_for(overrides: &HashMap<String, String>, entry: &DiscoveredFile) -> Option<String> {
    // Python: overrides.get(abspath) or overrides.get(display) or src
    if let Some(ab) = &entry.abspath {
        if let Some(s) = overrides.get(ab) {
            if !s.is_empty() {
                return Some(s.clone());
            }
        }
    }
    if let Some(s) = overrides.get(&entry.display) {
        if !s.is_empty() {
            return Some(s.clone());
        }
    }
    None
}

/// `mutate._find_decl`
pub fn find_decl<'p>(prog: &'p Prog, symbol: &str) -> (String, Option<&'p FnDef>, String) {
    if let Some(sig) = prog.fns.get(symbol) {
        let module = symbol.split("::").next().unwrap_or("").to_string();
        return (symbol.to_string(), sig.decl.as_ref(), module);
    }
    let mut mods: Vec<&(String, FileAst)> = prog.modules.iter().collect();
    mods.sort_by(|a, b| a.0.cmp(&b.0));
    for (mod_name, file) in mods {
        for item in &file.items {
            if let Item::Fn(decl) = item {
                if decl.kind == "fn" && decl.name == symbol {
                    return (format!("{}::{}", mod_name, decl.name), Some(decl), mod_name.clone());
                }
            }
        }
    }
    (String::new(), None, String::new())
}

fn make_ctx(seed: i64, cwd: &str) -> Ctx {
    let mut ctx = Ctx::new();
    ctx.fuel = Some(10_000_000);
    ctx.seed = seed as i128;
    ctx.deterministic = true;
    ctx.fs_root = Some(cwd.to_string());
    ctx.net_allowed = false;
    ctx
}

/// `mutate._run_suite` — returns (failure labels, total).
/// Python's bare `except Exception` maps to failure labels;
/// Rust traps and panics both count.
pub fn run_suite(
    checker: &mut Checker,
    oracle: Option<(String, Option<FnDef>, Option<Vec<Ty>>)>,
) -> (Vec<String>, usize) {
    // Snapshot cases (Option<TyRef> preserved), then resolve param
    // tys (tyref_to_ty needs &mut Checker).
    struct CaseSnap {
        qname: String,
        is_prop: bool,
        ptys: Vec<Ty>,
    }
    let mut snaps: Vec<(String, bool, Vec<Option<rift_core::ast::TyRef>>)> = Vec::new();
    let mut prop_decls: HashMap<String, FnDef> = HashMap::new();
    {
        let prog0 = &checker.prog;
        let mut mods: Vec<&(String, FileAst)> = prog0.modules.iter().collect();
        mods.sort_by(|a, b| a.0.cmp(&b.0));
        for (mod_name, file) in mods {
            for item in &file.items {
                if let Item::Fn(decl) = item {
                    if decl.kind == "test" || decl.kind == "prop" {
                        let qname = format!("{}::{}", mod_name, decl.name);
                        snaps.push((
                            qname.clone(),
                            decl.kind == "prop",
                            decl.params.iter().map(|pp| pp.ty.clone()).collect(),
                        ));
                        if decl.kind == "prop" {
                            prop_decls.insert(qname, decl.clone());
                        }
                    }
                }
            }
        }
    }
    let mut cases2: Vec<CaseSnap> = Vec::new();
    for (qname, is_prop, params) in snaps {
        let mut ptys: Vec<Ty> = Vec::new();
        for p in &params {
            match p {
                Some(tr) => ptys.push(checker.tyref_to_ty(Some(tr), None)),
                None => ptys.push(Ty::Any),
            }
        }
        cases2.push(CaseSnap {
            qname,
            is_prop,
            ptys,
        });
    }
    let prog = &checker.prog;
    let fns = rift_rir::lower_program(prog, checker);
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let make = |seed: i64| -> Machine<'_> {
        Machine::new(Some(prog), fns.clone(), make_ctx(seed, &cwd), true)
    };
    let mut failures: Vec<String> = Vec::new();
    let mut total = 0usize;
    for case in &cases2 {
        total += 1;
        let failed = if !case.is_prop {
            let r = catch_unwind(AssertUnwindSafe(|| {
                let mut m = make(0);
                m.call(&case.qname, Vec::new())
            }));
            !matches!(r, Ok(Ok(_)))
        } else {
            let decl = &prop_decls[&case.qname];
            let make_machine = |seed: i64| make(seed);
            let r = catch_unwind(AssertUnwindSafe(|| {
                fuzz::run_prop(&make_machine, prog, &case.qname, 50, 0, decl, &case.ptys)
            }));
            match r {
                Ok(res) => !res.ok,
                Err(_) => true,
            }
        };
        if failed {
            failures.push(case.qname.clone());
        }
    }
    if let Some((qname, decl_opt, sig_tys)) = &oracle {
        if let (Some(decl), Some(ptys)) = (decl_opt, sig_tys) {
            if !decl.reqs.is_empty() || !decl.enss.is_empty() {
                total += 1;
                let make_machine = |seed: i64| make(seed);
                let r = catch_unwind(AssertUnwindSafe(|| {
                    fuzz::run_prop(&make_machine, prog, qname, 50, 0, decl, ptys)
                }));
                let failed = match r {
                    Ok(res) => !res.ok,
                    Err(_) => true,
                };
                if failed {
                    failures.push(format!("{} (contract)", qname));
                }
            }
        }
    }
    (failures, total)
}

fn js(k: &str, v: Json) -> (String, Json) {
    (k.to_string(), v)
}

/// `mutate.run_mutation`
pub fn run_mutation(target: &str, symbol: Option<&str>, max_mutants: i64) -> Result<Json, MutError> {
    let mut loaded = load_modules(target, &HashMap::new())?;
    if !loaded.diags.is_empty() {
        let parts: Vec<String> = loaded
            .diags
            .iter()
            .take(3)
            .map(|d| format!("{} {}", d.id, d.msg))
            .collect();
        return Err(MutError::Value(format!(
            "program has Tier-0 diagnostics; fix those first: {}",
            parts.join("; ")
        )));
    }
    let prog = &loaded.checker.prog;
    let mut by_module: HashMap<String, (String, Option<String>, String)> = HashMap::new();
    for f in &loaded.files {
        by_module.insert(
            f.module.clone(),
            (f.display.clone(), f.abspath.clone(), f.source.clone()),
        );
    }

    let targets: Vec<(String, FnDef, String)>;
    let report_symbol: String;
    match symbol {
        Some(sym) => {
            let (qname, decl, module) = find_decl(prog, sym);
            let decl = match decl {
                Some(d) => d.clone(),
                None => {
                    return Err(MutError::Key(format!(
                        "E091: symbol '{}' not found",
                        sym
                    )))
                }
            };
            report_symbol = qname.clone();
            targets = vec![(qname, decl, module)];
        }
        None => {
            let mut t: Vec<(String, FnDef, String)> = Vec::new();
            let mut mods: Vec<&(String, FileAst)> = prog.modules.iter().collect();
            mods.sort_by(|a, b| a.0.cmp(&b.0));
            for (mod_name, file) in mods {
                for item in &file.items {
                    if let Item::Fn(decl) = item {
                        if decl.kind == "fn" {
                            t.push((
                                format!("{}::{}", mod_name, decl.name),
                                decl.clone(),
                                mod_name.clone(),
                            ));
                        }
                    }
                }
            }
            report_symbol = "*".to_string();
            targets = t;
        }
    }

    let (base_failures, test_count) = run_suite(&mut loaded.checker, None);
    if !base_failures.is_empty() {
        return Err(MutError::Value(format!(
            "original test suite fails ({}); mutation results would be meaningless",
            base_failures.join(", ")
        )));
    }

    struct Cand {
        m: Mutant,
        symbol: String,
        file: String,
        abspath: Option<String>,
        src: String,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for (qname, decl, module) in &targets {
        let (display, abspath, src) = by_module
            .get(module)
            .cloned()
            .unwrap_or_else(|| (String::new(), None, String::new()));
        for m in collect_mutants(&src, decl) {
            cands.push(Cand {
                m,
                symbol: qname.clone(),
                file: display.clone(),
                abspath: abspath.clone(),
                src: src.clone(),
            });
        }
    }
    let cap = max_mutants.max(0) as usize;
    cands.truncate(cap);

    let mut survived: Vec<Json> = Vec::new();
    let mut killed: i64 = 0;
    for c in &cands {
        let bsrc = c.src.as_bytes();
        let mut mutated_bytes: Vec<u8> = Vec::with_capacity(bsrc.len());
        mutated_bytes.extend_from_slice(&bsrc[..c.m.start.min(bsrc.len())]);
        mutated_bytes.extend_from_slice(c.m.repl.as_bytes());
        mutated_bytes.extend_from_slice(&bsrc[c.m.end.min(bsrc.len())..]);
        let mutated = String::from_utf8_lossy(&mutated_bytes).into_owned();
        let key = c.abspath.clone().unwrap_or_else(|| c.file.clone());
        let mut overrides: HashMap<String, String> = HashMap::new();
        overrides.insert(key, mutated);
        let mut mloaded = match load_modules(target, &overrides) {
            Ok(l) => l,
            Err(MutError::Value(_)) => {
                killed += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        if !mloaded.diags.is_empty() {
            killed += 1;
            continue;
        }
        let (mq, mdecl, _mm) = find_decl(&mloaded.checker.prog, &c.symbol);
        let _ = mq;
        let sig_tys: Option<Vec<Ty>> = mloaded
            .checker
            .prog
            .fns
            .get(&c.symbol)
            .map(|s| s.params.iter().map(|p| p.1.clone()).collect());
        let oracle_decl: Option<FnDef> = mdecl.cloned();
        let suite = catch_unwind(AssertUnwindSafe(|| {
            run_suite(
                &mut mloaded.checker,
                Some((c.symbol.clone(), oracle_decl, sig_tys)),
            )
        }));
        let failures = match suite {
            Ok((f, _)) => f,
            Err(_) => {
                killed += 1;
                continue;
            }
        };
        if !failures.is_empty() {
            killed += 1;
        } else {
            survived.push(Json::Object(vec![
                js("symbol", Json::Str(c.symbol.clone())),
                js("line", Json::Int(c.m.line as i128)),
                js("orig", Json::Str(c.m.orig.clone())),
                js("mut", Json::Str(c.m.repl.clone())),
                js("op", Json::Str(c.m.op.clone())),
            ]));
        }
    }

    let total = cands.len() as i128;
    let mut fields: Vec<(String, Json)> = vec![
        js("ok", Json::Bool(survived.is_empty())),
        js("symbol", Json::Str(report_symbol)),
        js("total", Json::Int(total)),
        js("killed", Json::Int(killed as i128)),
        js("survived", Json::Array(survived)),
        js("tests_run", Json::Int(test_count as i128)),
    ];
    // No tests (and no req/ens contracts) covering the symbol: a
    // "survived" mutant then means nothing was watching, not that
    // a real test missed it — say so explicitly for agents.
    let has_contracts = targets
        .iter()
        .any(|(_, decl, _)| !decl.reqs.is_empty() || !decl.enss.is_empty());
    if test_count == 0 && !has_contracts {
        fields.push(js(
            "warning",
            Json::Str("zero_tests_covering_symbol".to_string()),
        ));
    }
    Ok(Json::Object(fields))
}
