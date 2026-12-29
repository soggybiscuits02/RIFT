//! Threaded-`par` extraction (port of cgen.py `_extract_pars`,
//! `_par_branch_fn`, `_par_spawn_code`) plus the `_defs_uses`
//! helper from rir.py (defs/uses components only, as used here).

use std::collections::{HashMap, HashSet};

use rift_core::json::Json;
use rift_rir::RirFn;

use crate::scalar::json_int;
use crate::{c_str, ig, ii_opt, sanitize, sy, term_get, term_kind, CGen};

pub struct BranchMeta {
    pub src: String,
    pub fnname: String,
    pub argtype: String,
    pub slots: Vec<String>,
    pub reg_ins: Vec<i64>,
}

/// rir.py `_defs_uses` — (defs, uses) as JSON value lists with
/// None entries filtered (the `d()` helper).
pub fn defs_uses(inst: &Json) -> (Vec<Json>, Vec<Json>) {
    fn d(idxs: Vec<Option<Json>>) -> Vec<Json> {
        idxs.into_iter().flatten().collect()
    }
    fn get(inst: &Json, k: &str) -> Option<Json> {
        match ig(inst, k) {
            Some(Json::Null) | None => None,
            Some(v) => Some(v.clone()),
        }
    }
    fn arr(inst: &Json, k: &str) -> Vec<Json> {
        crate::iarr(inst, k).to_vec()
    }
    let op = match ig(inst, "op") {
        Some(Json::Str(s)) => s.as_str(),
        _ => "",
    };
    match op {
        "const" | "load" | "alloc" | "range" | "len" => (d(vec![get(inst, "dst")]), vec![]),
        "closure" => {
            let uses = match ig(inst, "captures") {
                Some(Json::Object(pairs)) => pairs.iter().map(|(_, v)| v.clone()).collect(),
                _ => vec![],
            };
            (d(vec![get(inst, "dst")]), uses)
        }
        "listlit" => (d(vec![get(inst, "dst")]), arr(inst, "elems")),
        "dictlit" => {
            let uses: Vec<Json> = crate::iarr(inst, "pairs")
                .iter()
                .flat_map(|p| p.as_array().cloned().unwrap_or_default())
                .collect();
            (d(vec![get(inst, "dst")]), uses)
        }
        "structlit" => {
            let uses: Vec<Json> = crate::iarr(inst, "fields")
                .iter()
                .filter_map(|f| f.as_array().and_then(|a| a.get(1)).cloned())
                .collect();
            (d(vec![get(inst, "dst")]), uses)
        }
        "binop" => (
            d(vec![get(inst, "dst")]),
            d(vec![get(inst, "a"), get(inst, "b")]),
        ),
        "unop" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "a")])),
        "indexget" => (
            d(vec![get(inst, "dst")]),
            d(vec![get(inst, "arr"), get(inst, "idx")]),
        ),
        "fieldget" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "obj")])),
        "store" => (vec![], d(vec![get(inst, "src")])),
        "fieldset" => (vec![], d(vec![get(inst, "obj"), get(inst, "val")])),
        "indexset" => (
            vec![],
            d(vec![get(inst, "arr"), get(inst, "idx"), get(inst, "val")]),
        ),
        "call" => {
            let uses = arr(inst, "args");
            (d(vec![get(inst, "dst")]), uses)
        }
        "callval" => {
            let mut uses: Vec<Json> = Vec::new();
            if let Some(f) = get(inst, "fn") {
                uses.push(f);
            }
            uses.extend(arr(inst, "args"));
            (d(vec![get(inst, "dst")]), uses)
        }
        "method" => {
            let mut uses: Vec<Json> = Vec::new();
            if let Some(o) = get(inst, "obj") {
                uses.push(o);
            }
            uses.extend(arr(inst, "args"));
            (d(vec![get(inst, "dst")]), uses)
        }
        "tasknew" => (d(vec![get(inst, "dst")]), arr(inst, "args")),
        "taskpoll" => (
            d(vec![get(inst, "dst"), get(inst, "ready")]),
            d(vec![get(inst, "obj")]),
        ),
        "taskcheck" => (
            d(vec![get(inst, "dst"), get(inst, "ready")]),
            d(vec![get(inst, "obj"), get(inst, "task")]),
        ),
        "taskawait" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "obj")])),
        "taskdone" => (vec![], d(vec![get(inst, "obj"), get(inst, "src")])),
        "taskget" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "obj")])),
        "taskset" => (vec![], d(vec![get(inst, "obj"), get(inst, "src")])),
        "contractcheck" => (vec![], d(vec![get(inst, "val")])),
        "snapcopy" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "src")])),
        "optprop" | "forceunwrap" => {
            (d(vec![get(inst, "dst")]), d(vec![get(inst, "src")]))
        }
        "assert" => (vec![], d(vec![get(inst, "cond")])),
        "mockbegin" => (vec![], d(vec![get(inst, "src")])),
        "refine" | "fueltick" | "mockend" | "dup" | "drop" => {
            (vec![], d(vec![get(inst, "src")]))
        }
        "reusealloc" => (d(vec![get(inst, "dst")]), d(vec![get(inst, "dead")])),
        _ => (d(vec![get(inst, "dst")]), vec![]),
    }
}

fn targets(term: &Json) -> Vec<i64> {
    match term_kind(term) {
        "jump" => term_get(term, "to")
            .and_then(json_int)
            .map(|t| vec![t])
            .unwrap_or_default(),
        "branch" => {
            let mut v = Vec::new();
            for k in ["then", "else"] {
                if let Some(t) = term_get(term, k).and_then(json_int) {
                    v.push(t);
                }
            }
            v
        }
        _ => vec![],
    }
}

impl<'a> CGen<'a> {
    pub fn extract_pars(
        &mut self,
        qname: &str,
        fn_: &RirFn,
        sizes: &HashMap<i64, i64>,
    ) -> (
        Vec<String>,
        HashMap<i64, i64>,
        HashMap<(i64, usize), Vec<BranchMeta>>,
    ) {
        let mut pre: Vec<String> = Vec::new();
        let mut skip: HashMap<i64, i64> = HashMap::new();
        let mut spawn_info: HashMap<(i64, usize), Vec<BranchMeta>> = HashMap::new();
        let mut par_counter = 0usize;
        let mut bids: Vec<i64> = fn_.blocks.iter().map(|(b, _)| *b).collect();
        bids.sort();
        for bid in bids {
            let blk = fn_.block(bid).unwrap();
            for (idx, inst) in blk.insts.iter().enumerate() {
                if !matches!(ig(inst, "op"), Some(Json::Str(s)) if s == "parbegin") {
                    continue;
                }
                let tasks = crate::iarr(inst, "tasks");
                let join_bb = ii_opt(inst, "join");
                if tasks.is_empty() || join_bb.is_none() {
                    continue;
                }
                let join_bb = join_bb.unwrap();
                let entries: Vec<i64> = tasks
                    .iter()
                    .map(|t| t.get("entry").and_then(json_int).unwrap_or(0))
                    .collect();
                let mut branch_sets: Vec<HashSet<i64>> = Vec::new();
                let mut ok = true;
                for e in &entries {
                    let mut stop_i: HashSet<i64> = entries.iter().cloned().collect();
                    stop_i.remove(e);
                    stop_i.insert(join_bb);
                    let mut inset: HashSet<i64> = HashSet::new();
                    let mut stack: Vec<i64> = vec![*e];
                    while let Some(b) = stack.pop() {
                        if inset.contains(&b) || stop_i.contains(&b) {
                            continue;
                        }
                        let bblk = match fn_.block(b) {
                            Some(x) => x,
                            None => {
                                ok = false;
                                continue;
                            }
                        };
                        inset.insert(b);
                        if term_kind(&bblk.term) == "ret" {
                            ok = false;
                        }
                        stack.extend(targets(&bblk.term));
                    }
                    for b in &inset {
                        let bblk = fn_.block(*b).unwrap();
                        for t in targets(&bblk.term) {
                            if !inset.contains(&t) && !stop_i.contains(&t) {
                                ok = false;
                            }
                        }
                    }
                    branch_sets.push(inset);
                }
                let mut seen: HashSet<i64> = HashSet::new();
                for sset in &branch_sets {
                    if !seen.is_disjoint(sset) {
                        ok = false;
                    }
                    seen.extend(sset.iter().cloned());
                }
                if !ok || branch_sets.iter().flatten().any(|b| skip.contains_key(b)) {
                    continue;
                }
                let mut branches: Vec<BranchMeta> = Vec::new();
                for (bi, inset) in branch_sets.iter().enumerate() {
                    let mut stop_i: HashSet<i64> = entries.iter().cloned().collect();
                    stop_i.remove(&entries[bi]);
                    stop_i.insert(join_bb);
                    let meta = self.par_branch_fn(qname, fn_, sizes, par_counter, bi, inset, &stop_i);
                    pre.push(meta.src.clone());
                    for b in inset {
                        skip.insert(*b, join_bb);
                    }
                    branches.push(meta);
                }
                spawn_info.insert((bid, idx), branches);
                par_counter += 1;
            }
        }
        (pre, skip, spawn_info)
    }

    fn par_branch_fn(
        &mut self,
        qname: &str,
        fn_: &RirFn,
        sizes: &HashMap<i64, i64>,
        par_idx: usize,
        bi: usize,
        inset: &HashSet<i64>,
        stop: &HashSet<i64>,
    ) -> BranchMeta {
        let base = sy(qname);
        let argtype = format!("ParArg_{}_{}_{}", base, par_idx, bi);
        let fnname = format!("{}__par{}_{}", base, par_idx, bi);
        let mut slot_names: HashSet<String> = HashSet::new();
        let mut regs_ref: HashSet<i64> = HashSet::new();
        let mut regs_def: HashSet<i64> = HashSet::new();
        let mut inset_sorted: Vec<i64> = inset.iter().cloned().collect();
        inset_sorted.sort();
        for b in &inset_sorted {
            let blk = fn_.block(*b).unwrap();
            for inst in &blk.insts {
                let (defs, uses) = defs_uses(inst);
                for x in &defs {
                    if let Some(i) = json_int(x) {
                        regs_def.insert(i);
                    }
                }
                for x in &uses {
                    if let Some(i) = json_int(x) {
                        regs_ref.insert(i);
                    }
                }
                if let Some(Json::Str(s)) = ig(inst, "slot") {
                    slot_names.insert(s.clone());
                }
                for sname in crate::iarr(inst, "slots") {
                    if let Json::Str(s) = sname {
                        slot_names.insert(s.clone());
                    }
                }
                let iop = match ig(inst, "op") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                if iop == "drop" {
                    if let Some(v) = ii_opt(inst, "val") {
                        regs_ref.insert(v);
                    }
                }
                if iop == "const" {
                    if let Some(v) = ig(inst, "val").and_then(json_int) {
                        regs_ref.remove(&v);
                    }
                }
            }
            if let Some(v) = term_get(&blk.term, "val").and_then(json_int) {
                regs_ref.insert(v);
            }
            if let Some(c) = term_get(&blk.term, "cond").and_then(json_int) {
                regs_ref.insert(c);
            }
        }
        let reg_ins: Vec<i64> = {
            let mut v: Vec<i64> = regs_ref.difference(&regs_def).cloned().collect();
            v.sort();
            v
        };
        let slot_list: Vec<String> = {
            let mut v: Vec<String> = slot_names.into_iter().collect();
            v.sort();
            v
        };
        let mut fields: Vec<String> = vec!["ParTrapHdr hdr;".to_string()];
        for s in &slot_list {
            fields.push(format!("Val **f_slot_{};", sanitize(s)));
        }
        for r in &reg_ins {
            fields.push(format!("Val *f_v{};", r));
        }
        fields.push("long long mem_limit; int depth;".to_string());
        let mut l: Vec<String> = vec![
            format!("typedef struct {{ {} }} {};", fields.join(" "), argtype),
            format!("static void *{}(void *arg) {{", fnname),
            format!("    {} *A = ({}*)arg;", argtype, argtype),
            "    tp_is_worker = 1; tp_hdr = &A->hdr;".to_string(),
            "    fuel_remaining = A->hdr.take;".to_string(),
            "    mem_limit = A->mem_limit;".to_string(),
            "    mem_used = 0;".to_string(),
            "    call_depth = A->depth;".to_string(),
        ];
        for s in &slot_list {
            l.push(format!(
                "    Val *slot_{} = *A->f_slot_{};",
                sanitize(s),
                sanitize(s)
            ));
        }
        for r in &reg_ins {
            l.push(format!("    Val *v{} = A->f_v{};", r, r));
        }
        let rest: Vec<i64> = {
            let mut v: Vec<i64> = regs_ref
                .union(&regs_def)
                .filter(|r| !reg_ins.contains(r))
                .cloned()
                .collect();
            v.sort();
            v
        };
        for r in &rest {
            l.push(format!("    Val *v{} = NULL;", r));
        }
        let exit_lines = |slot_list: &[String]| -> Vec<String> {
            let mut out: Vec<String> = slot_list
                .iter()
                .map(|s| format!("    *A->f_slot_{} = slot_{};", sanitize(s), sanitize(s)))
                .collect();
            out.push("    A->hdr.consumed = (A->hdr.take < 0) ? 0 : (A->hdr.take - fuel_remaining);".to_string());
            out.push("    A->hdr.mem_used = mem_used;".to_string());
            out.push("    return NULL;".to_string());
            out
        };
        for b in &inset_sorted {
            let blk = fn_.block(*b).unwrap();
            l.push(format!("  L{}:;", b));
            for inst in &blk.insts {
                let ls = self.inst(qname, inst, sizes);
                l.extend(ls);
            }
            match term_kind(&blk.term) {
                "jump" => {
                    let to = term_get(&blk.term, "to").and_then(json_int).unwrap_or(0);
                    if stop.contains(&to) {
                        l.extend(exit_lines(&slot_list));
                    } else {
                        l.push(format!("    goto L{};", to));
                    }
                }
                "branch" => {
                    let cond = term_get(&blk.term, "cond").and_then(json_int).unwrap_or(0);
                    let then = term_get(&blk.term, "then").and_then(json_int).unwrap_or(0);
                    let els = term_get(&blk.term, "else").and_then(json_int).unwrap_or(0);
                    let t_then = stop.contains(&then);
                    let t_else = stop.contains(&els);
                    if t_then && t_else {
                        l.extend(exit_lines(&slot_list));
                    } else if t_then {
                        l.push(format!("    if (!truthy(v{})) goto L{};", cond, els));
                        l.extend(exit_lines(&slot_list));
                    } else if t_else {
                        l.push(format!("    if (truthy(v{})) goto L{};", cond, then));
                        l.extend(exit_lines(&slot_list));
                    } else {
                        l.push(format!(
                            "    if (truthy(v{})) goto L{}; else goto L{};",
                            cond, then, els
                        ));
                    }
                }
                _ => l.extend(exit_lines(&slot_list)),
            }
        }
        l.push("    return NULL;".to_string());
        l.push("}".to_string());
        BranchMeta {
            src: l.join("\n"),
            fnname,
            argtype,
            slots: slot_list,
            reg_ins,
        }
    }

    pub fn par_spawn_code(&self, qname: &str, branches: &[BranchMeta]) -> Vec<String> {
        let sym = c_str(qname);
        let mut l: Vec<String> = vec!["    {".to_string()];
        for (i, m) in branches.iter().enumerate() {
            l.push(format!("    {} A{}; pthread_t th{};", m.argtype, i, i));
        }
        for (i, m) in branches.iter().enumerate() {
            for s in &m.slots {
                l.push(format!(
                    "    A{}.f_slot_{} = &slot_{};",
                    i,
                    sanitize(s),
                    sanitize(s)
                ));
            }
            for r in &m.reg_ins {
                l.push(format!("    A{}.f_v{} = v{};", i, r, r));
            }
            l.push(format!(
                "    A{i}.hdr.code = NULL; A{i}.hdr.take = fuel_remaining; A{i}.hdr.consumed = 0; A{i}.hdr.mem_used = 0; A{i}.mem_limit = mem_limit; A{i}.depth = call_depth;"
            ));
        }
        for (i, m) in branches.iter().enumerate() {
            l.push(format!(
                "    pthread_create(&th{}, NULL, {}, &A{});",
                i, m.fnname, i
            ));
        }
        for i in 0..branches.len() {
            l.push(format!("    pthread_join(th{}, NULL);", i));
        }
        for i in 0..branches.len() {
            l.push(format!(
                "    if (A{i}.hdr.code) trap_now(A{i}.hdr.code, A{i}.hdr.msg, A{i}.hdr.sym);"
            ));
        }
        let cons: Vec<String> = (0..branches.len()).map(|i| format!("A{}.hdr.consumed", i)).collect();
        let mems: Vec<String> = (0..branches.len()).map(|i| format!("A{}.hdr.mem_used", i)).collect();
        l.push(format!(
            "    if (fuel_remaining >= 0) {{ fuel_remaining -= ({}){} if (fuel_remaining < 0) trap_now(\"E901\", \"fuel exhausted\", {}); }}",
            cons.join(" + "),
            ";",
            sym
        ));
        l.push(format!(
            "    mem_used += ({}); if (mem_limit >= 0 && mem_used > mem_limit) trap_now(\"E902\", \"memory limit exceeded\", {});",
            mems.join(" + "),
            sym
        ));
        l.push("    }".to_string());
        l
    }
}

