//! `cmd_test` equivalent — transcription of the `rift test`
//! command logic from `cli.py`, in agent mode (the lines the Python
//! devmcp `_test` wraps) plus structured per-test records for the
//! human-mode driver.

use std::time::Instant;

use rift_core::ast::{FnDef, Item};
use rift_core::json::Json;
use rift_core::types::{Checker, Prog, Ty};

use crate::fuzz;
use crate::machine::Machine;
use crate::runtime::Ctx;

pub struct TestRecord {
    pub qname: String,
    pub kind: String,
    pub label: String,
    pub passed: bool,
    pub failure: String,
    pub extra: String,
    pub ms: f64,
}

pub struct TestOutcome {
    pub records: Vec<TestRecord>,
    /// Agent-mode JSON lines (failure entries + summary), dumps
    /// with Python `json.dumps(..., separators=(",", ":"))`
    /// (ensure_ascii=True default), in print order.
    pub lines: Vec<String>,
    pub passed: i128,
    pub total: i128,
    pub total_ms: f64,
}

struct CaseSnap {
    qname: String,
    label: String,
    kind: String,
    decl: FnDef,
    param_tys: Vec<Ty>,
}

fn js(k: &str, v: Json) -> (String, Json) {
    (k.to_string(), v)
}

pub fn cmd_test_agent(
    checker: &mut Checker,
    fns: Vec<(String, rift_rir::RirFn)>,
    fuel_opt: Option<i128>,
    filter: Option<&str>,
    iterations: i128,
    cwd: &str,
    agent: bool,
    blame: bool,
) -> TestOutcome {
    let fuel = fuel_opt.filter(|f| *f != 0).unwrap_or(10_000_000);
    let iterations = if iterations == 0 { 200 } else { iterations };

    // Snapshot test cases (clone decls + resolve param tys).
    let mut cases: Vec<CaseSnap> = Vec::new();
    {
        let prog = &checker.prog;
        let mut mods: Vec<&(String, rift_core::ast::FileAst)> = prog.modules.iter().collect();
        mods.sort_by(|a, b| a.0.cmp(&b.0));
        for (mod_name, file) in mods {
            for item in &file.items {
                if let Item::Fn(decl) = item {
                    if ["test", "prop", "verify"].contains(&decl.kind.as_str()) {
                        let label = if decl.title.is_empty() {
                            decl.name.clone()
                        } else {
                            decl.title.clone()
                        };
                        cases.push(CaseSnap {
                            qname: format!("{}::{}", mod_name, decl.name),
                            label,
                            kind: decl.kind.clone(),
                            decl: decl.clone(),
                            param_tys: Vec::new(),
                        });
                    }
                }
            }
        }
    }
    for case in cases.iter_mut() {
        let mut tys = Vec::new();
        for p in &case.decl.params {
            match &p.ty {
                Some(tr) => tys.push(checker.tyref_to_ty(Some(tr), None)),
                None => tys.push(Ty::Any),
            }
        }
        case.param_tys = tys;
    }
    let prog: &Prog = &checker.prog;

    let make = |seed: i64, fns: &Vec<(String, rift_rir::RirFn)>| -> Machine<'_> {
        let mut ctx = Ctx::new();
        ctx.fuel = Some(fuel);
        ctx.seed = seed as i128;
        ctx.deterministic = true;
        ctx.blame = blame;
        ctx.fs_root = Some(cwd.to_string());
        ctx.net_allowed = false;
        Machine::new(Some(prog), fns.clone(), ctx, true)
    };

    let mut records: Vec<TestRecord> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut failures: Vec<Json> = Vec::new();
    let mut passed: i128 = 0;
    let t0 = Instant::now();

    for case in &cases {
        if let Some(f) = filter {
            if !case.label.contains(f) && !case.qname.contains(f) {
                continue;
            }
        }
        let ts = Instant::now();
        let mut failure: Option<String> = None;
        let mut extra = String::new();
        match case.kind.as_str() {
            "test" => {
                let mut machine = make(0, &fns);
                if let Err(t) = machine.call(&case.qname, Vec::new()) {
                    failure = Some(format!("{}: {}", t.code, t.msg));
                    let mut entry: Vec<(String, Json)> = vec![
                        js("test", Json::Str(case.qname.clone())),
                        js("kind", Json::Str(case.kind.clone())),
                        js("pass", Json::Bool(false)),
                        js("id", Json::Str(t.code.clone())),
                        js("msg", Json::Str(t.msg.clone())),
                        js(
                            "bindings",
                            t.detail_get("bindings").cloned().unwrap_or(Json::Object(Vec::new())),
                        ),
                    ];
                    if let Some(b) = t.detail_get("blame") {
                        entry.push(js("blame", b.clone()));
                    }
                    failures.push(Json::Object(entry));
                }
            }
            "prop" => {
                let make_machine = |seed: i64| make(seed, &fns);
                let res = fuzz::run_prop(
                    &make_machine,
                    prog,
                    &case.qname,
                    iterations,
                    0,
                    &case.decl,
                    &case.param_tys,
                );
                if !res.ok {
                    let failmsg = res.error.clone().unwrap_or_else(|| "prop failed".to_string());
                    extra = format!("counterexample: {}", res.counterexample.join(", "));
                    failure = Some(failmsg.clone());
                    let mut entry: Vec<(String, Json)> = vec![
                        js("test", Json::Str(case.qname.clone())),
                        js("kind", Json::Str("prop".to_string())),
                        js("pass", Json::Bool(false)),
                        js("msg", Json::Str(failmsg)),
                        js(
                            "counterexample",
                            Json::Array(
                                res.counterexample.iter().map(|s| Json::Str(s.clone())).collect(),
                            ),
                        ),
                    ];
                    if let Some(b) = &res.blame {
                        entry.push(js("blame", b.clone()));
                    }
                    failures.push(Json::Object(entry));
                }
            }
            "verify" => {
                let make_machine = |seed: i64| make(seed, &fns);
                let res = fuzz::run_verify(&make_machine, &case.qname);
                if !res.ok {
                    let failmsg = res.error.clone().unwrap_or_else(|| "verify failed".to_string());
                    extra = format!("states explored: {}", res.states);
                    failure = Some(failmsg.clone());
                    let mut entry: Vec<(String, Json)> = vec![
                        js("test", Json::Str(case.qname.clone())),
                        js("kind", Json::Str("verify".to_string())),
                        js("pass", Json::Bool(false)),
                        js("msg", Json::Str(failmsg.clone())),
                        js("seed", res.seed.map(Json::Int).unwrap_or(Json::Null)),
                    ];
                    if let Some(schedule) = &res.schedule {
                        let err_code = failmsg.split(':').next().unwrap_or("").to_string();
                        entry.push(js("err", Json::Str(err_code)));
                        entry.push(js(
                            "schedule",
                            Json::Array(
                                schedule
                                    .iter()
                                    .map(|(t, ev)| {
                                        Json::Array(vec![Json::Int(*t as i128), ev.clone()])
                                    })
                                    .collect(),
                            ),
                        ));
                        entry.push(js("trace", Json::Str("race.rlog".to_string())));
                        // write race.rlog exactly like cli.cmd_test
                        let mut content = String::new();
                        content.push_str(&format!(
                            "{{\"eff\": \"@prog\", \"fn\": {}, \"seed\": {}}}\n",
                            Json::Str(case.qname.clone()).dumps(true),
                            res.seed.unwrap_or(0)
                        ));
                        if let Some(choices) = &res.choices {
                            for t in choices {
                                content.push_str(&format!(
                                    "{{\"eff\": \"@sched\", \"op\": \"switch\", \"task\": {}, \"result\": {}}}\n",
                                    t, t
                                ));
                            }
                        }
                        let _ = std::fs::write("race.rlog", content);
                        extra.push_str(
                            "; interleaving written to race.rlog (rift replay <prog> --trace race.rlog)",
                        );
                    }
                    if let Some(b) = &res.blame {
                        entry.push(js("blame", b.clone()));
                    }
                    failures.push(Json::Object(entry));
                }
            }
            _ => {}
        }
        let ok = failure.is_none();
        if ok {
            passed += 1;
        } else if agent && (case.kind == "test" || case.kind == "verify") {
            if let Some(last) = failures.last() {
                lines.push(last.dumps(true));
            }
        }
        records.push(TestRecord {
            qname: case.qname.clone(),
            kind: case.kind.clone(),
            label: case.label.clone(),
            passed: ok,
            failure: failure.unwrap_or_default(),
            extra,
            ms: ts.elapsed().as_secs_f64() * 1000.0,
        });
    }
    let total = records.len() as i128;
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if agent {
        let summary = Json::Object(vec![
            js("ok", Json::Bool(passed == total)),
            js("passed", Json::Int(passed)),
            js("failed", Json::Int(total - passed)),
            js("total", Json::Int(total)),
            js("ms", Json::Float((total_ms * 10.0).round() / 10.0)),
        ]);
        lines.push(summary.dumps(true));
    }
    TestOutcome {
        records,
        lines,
        passed,
        total,
        total_ms,
    }
}
