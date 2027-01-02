//! AST -> RIR lowering — transcription of the `Lowerer` class in
//! `src/rift/rir.py`. Every method mirrors its Python counterpart's
//! allocation order (val ids, block ids, slot creation, dict key
//! insertion) so emitted RIR JSON is byte-identical.

use crate::{inst, jobj, jint, jstr, jstrs, sp_opt, span_json, Inst, RirBlock, RirFn};
use rift_core::ast::{
    CasePayload, Expr, ExprItem, ExprValue, FnDef, Item, MatchCase, Param, Pattern, Stmt,
};
use rift_core::Span;
use rift_core::json::Json;
use rift_core::types::{Checker, Prog, Ty};

/// Insertion-ordered name -> slot env (Python dict).
pub type Env = Vec<(String, String)>;

fn env_get(env: &Env, key: &str) -> Option<String> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn env_has(env: &Env, key: &str) -> bool {
    env.iter().any(|(k, _)| k == key)
}

fn env_set(env: &mut Env, key: &str, val: &str) {
    if let Some(e) = env.iter_mut().find(|(k, _)| k == key) {
        e.1 = val.to_string();
    } else {
        env.push((key.to_string(), val.to_string()));
    }
}

fn expr_name(e: &Expr) -> String {
    match &e.value {
        ExprValue::Name(s) | ExprValue::Op(s) | ExprValue::Str(s) => s.clone(),
        _ => String::new(),
    }
}

fn pat_name(p: &Pattern) -> String {
    match &p.value {
        ExprValue::Name(s) | ExprValue::Op(s) | ExprValue::Str(s) => s.clone(),
        _ => String::new(),
    }
}

fn const_val(v: &ExprValue) -> Json {
    match v {
        ExprValue::Int(i) => Json::Int(*i),
        ExprValue::Float(f) => Json::Float(*f),
        ExprValue::Str(s) => Json::Str(s.clone()),
        ExprValue::Bool(b) => Json::Bool(*b),
        ExprValue::Name(s) | ExprValue::Op(s) => Json::Str(s.clone()),
        ExprValue::None => Json::Null,
    }
}

fn own_mode(own: &str) -> &'static str {
    match own {
        "~" => "~",
        "own" => "own",
        _ => "arc",
    }
}

fn decl_slot_mode(p: &Param) -> &'static str {
    own_mode(&p.own)
}

/// Python `str(attr_arg)`: the parser stores raw token texts in
/// Rust; string-literal args need decoding to the token value.
fn attr_arg_str(raw: &str) -> String {
    if raw.starts_with('"') {
        if let Ok(toks) = rift_core::lexer::lex(raw) {
            for t in &toks {
                if let Some(rift_core::lexer::TokenValue::Str(s)) = &t.value {
                    return s.clone();
                }
            }
        }
    }
    raw.to_string()
}

#[derive(Clone)]
struct AsyncCtx {
    done_bb: i64,
    result_slot: String,
    state_slot: String,
    task_slot: String,
    sites: Vec<i64>,
}

pub struct Lowerer<'a> {
    prog: &'a Prog,
    checker: &'a Checker,
    pub fns: Vec<(String, RirFn)>,
    lambda_counter: i64,
    contract_counter: i64,
    contract_mode: bool,
    cur: Option<i64>,
    async_ctx: Option<AsyncCtx>,
    presult: bool,
}

impl<'a> Lowerer<'a> {
    pub fn new(prog: &'a Prog, checker: &'a Checker) -> Self {
        Lowerer {
            prog,
            checker,
            fns: Vec::new(),
            lambda_counter: 0,
            contract_counter: 0,
            contract_mode: false,
            cur: None,
            async_ctx: None,
            presult: false,
        }
    }

    // ------------------------------------------------------------ util
    fn new_block(&self, fn_: &mut RirFn) -> i64 {
        let bid = fn_.next_block;
        fn_.next_block += 1;
        fn_.blocks.push((bid, RirBlock::default()));
        bid
    }

    fn fresh_val(&self, fn_: &mut RirFn) -> i64 {
        let v = fn_.next_val;
        fn_.next_val += 1;
        v
    }

    fn emit(&self, fn_: &mut RirFn, cur_in: i64, mut inst: Inst) -> (i64, usize) {
        let mut cur = cur_in;
        if let Some(blk) = fn_.block(cur) {
            if blk.term != Json::Null && self.cur.is_some() {
                cur = self.cur.unwrap();
            }
        }
        if !inst.iter().any(|(k, _)| k == "span") {
            inst.push(("span".to_string(), Json::Null));
        }
        let blk = fn_.block_mut(cur);
        blk.insts.push(Json::Object(inst));
        (cur, blk.insts.len() - 1)
    }

    fn set_term(&self, fn_: &mut RirFn, cur: i64, term: Json) {
        fn_.block_mut(cur).term = term;
    }

    fn fresh_slot(&self, fn_: &mut RirFn, base: &str, mode: &str) -> String {
        let slot = format!("{}#{}", base, fn_.next_val);
        fn_.next_val += 1;
        if !fn_.slots.contains(&slot) {
            fn_.slots.push(slot.clone());
        }
        fn_.set_slot_mode(&slot, mode);
        slot
    }

    fn load_slot(&self, fn_: &mut RirFn, cur: i64, slot: &str, span: Option<&Span>) -> i64 {
        let dst = self.fresh_val(fn_);
        let mode = fn_.slot_mode(slot).to_string();
        fn_.set_val_mode(dst, &mode);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("load")),
                ("dst", jint(dst)),
                ("slot", jstr(slot)),
                ("span", sp_opt(span)),
            ]),
        );
        dst
    }

    fn store_slot(&self, fn_: &mut RirFn, cur: i64, slot: &str, src: i64, span: Option<&Span>) {
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("store")),
                ("slot", jstr(slot)),
                ("src", jint(src)),
                ("span", sp_opt(span)),
            ]),
        );
    }

    fn alloc(&self, fn_: &mut RirFn, cur: i64, size: i64, mode: &str, span: Option<&Span>) -> i64 {
        let dst = self.fresh_val(fn_);
        fn_.set_val_size(dst, size);
        fn_.set_val_mode(dst, mode);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("alloc")),
                ("dst", jint(dst)),
                ("size", jint(size)),
                ("mode", jstr(mode)),
                ("span", sp_opt(span)),
            ]),
        );
        dst
    }

    fn const_(&self, fn_: &mut RirFn, cur: i64, val: Json, span: Option<&Span>) -> i64 {
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("const")),
                ("dst", jint(dst)),
                ("val", val),
                ("span", sp_opt(span)),
            ]),
        );
        dst
    }

    fn param_mode(&self, sym: &str, p: &Param) -> String {
        match self.checker.slot_mode_of(sym, &p.name) {
            Some(m) if !m.is_empty() => m,
            _ => decl_slot_mode(p).to_string(),
        }
    }

    // ------------------------------------------------------------ entry
    pub fn lower_program(&mut self) -> Vec<(String, RirFn)> {
        let mut decls: Vec<(String, FnDef)> = Vec::new();
        for (mod_name, f) in &self.prog.modules {
            for it in &f.items {
                if let Item::Fn(fd) = it {
                    decls.push((mod_name.clone(), fd.clone()));
                }
            }
        }
        for (mod_name, decl) in &decls {
            self.lower_decl(mod_name, decl);
        }
        std::mem::take(&mut self.fns)
    }

    /// Lower one top-level decl (the per-symbol-cache entry unit):
    /// dispatches extern/async/plain exactly like `lower_program`,
    /// appending the decl's fn group (owner + synthetics) to
    /// `self.fns` in lowering order.
    pub fn lower_decl(&mut self, mod_name: &str, decl: &FnDef) {
        if decl.is_extern {
            self.lower_extern(mod_name, decl);
        } else if decl.is_async && decl.kind == "fn" {
            self.lower_async(mod_name, decl);
        } else {
            self.lower_fn(mod_name, decl, None, None, false);
        }
    }

    fn lower_extern(&mut self, mod_name: &str, decl: &FnDef) {
        let sym = format!("{}::{}", mod_name, decl.name);
        let mut fn_ = RirFn::new_fn(&sym, decl.params.iter().map(|p| p.name.clone()).collect());
        let entry = self.new_block(&mut fn_);
        fn_.entry = entry;
        let mut param_slots = Vec::new();
        for p in &decl.params {
            param_slots.push(self.fresh_slot(&mut fn_, &p.name, "arc"));
        }
        fn_.param_slots = param_slots;
        let mut csym = decl.name.clone();
        for a in &decl.attrs {
            if a.name == "sym" && !a.args.is_empty() {
                csym = attr_arg_str(&a.args[0]);
            }
        }
        fn_.extern_sym = Some(csym);
        self.cur = Some(entry);
        let none_v = self.const_(&mut fn_, entry, Json::Null, None);
        self.set_term(
            &mut fn_,
            entry,
            jobj(vec![("kind", jstr("ret")), ("val", jint(none_v))]),
        );
        self.fns.push((sym, fn_));
    }

    // ------------------------------------------------------------ async
    fn lower_async(&mut self, mod_name: &str, decl: &FnDef) {
        let sym = format!("{}::{}", mod_name, decl.name);
        let poll_sym = format!("{}__poll", sym);
        let (param_names, task_slot, state_slot) =
            self._lower_poll_fn(mod_name, decl, &sym, &poll_sym);
        let mut wfn = RirFn::new_fn(&sym, decl.params.iter().map(|p| p.name.clone()).collect());
        let entry = self.new_block(&mut wfn);
        wfn.entry = entry;
        let mut args_regs = Vec::new();
        for p in &decl.params {
            let mode = self.param_mode(&sym, p);
            let slot = self.fresh_slot(&mut wfn, &p.name, &mode);
            wfn.param_slots.push(slot.clone());
            args_regs.push(self.load_slot(&mut wfn, entry, &slot, Some(&decl.span)));
        }
        let dst = self.fresh_val(&mut wfn);
        self.emit(
            &mut wfn,
            entry,
            inst(vec![
                ("op", jstr("tasknew")),
                ("dst", jint(dst)),
                ("poller", jstr(&poll_sym)),
                ("slots", jstrs(&param_names)),
                ("task_slot", jstr(&task_slot)),
                ("state_slot", jstr(&state_slot)),
                (
                    "args",
                    Json::Array(args_regs.iter().map(|v| jint(*v)).collect()),
                ),
                ("span", span_json(&decl.span)),
            ]),
        );
        self.set_term(
            &mut wfn,
            entry,
            jobj(vec![("kind", jstr("ret")), ("val", jint(dst))]),
        );
        self.fns.push((sym, wfn));
    }

    fn _lower_poll_fn(
        &mut self,
        _mod_name: &str,
        decl: &FnDef,
        sym: &str,
        poll_sym: &str,
    ) -> (Vec<String>, String, String) {
        let mut fn_ = RirFn::new_fn(poll_sym, vec!["__task".to_string()]);
        let task_slot = self.fresh_slot(&mut fn_, "__task", "arc");
        fn_.param_slots = vec![task_slot.clone()];
        let entry = self.new_block(&mut fn_);
        fn_.entry = entry;
        let body_entry = self.new_block(&mut fn_);
        let done_bb = self.new_block(&mut fn_);
        let result_slot = self.fresh_slot(&mut fn_, "__result", "arc");
        let state_slot = self.fresh_slot(&mut fn_, "__tstate", "arc");
        let mut env: Env = Vec::new();
        let mut param_names: Vec<String> = Vec::new();
        for p in &decl.params {
            let mode = self.param_mode(sym, p);
            let slot = self.fresh_slot(&mut fn_, &p.name, &mode);
            env_set(&mut env, &p.name, &slot);
            param_names.push(slot);
        }
        self.async_ctx = Some(AsyncCtx {
            done_bb,
            result_slot: result_slot.clone(),
            state_slot: state_slot.clone(),
            task_slot: task_slot.clone(),
            sites: Vec::new(),
        });
        self.cur = Some(body_entry);
        let body = &decl.body;
        let mut cur: i64;
        if !body.is_empty()
            && body[body.len() - 1].kind == "match"
            && decl.kind == "fn"
        {
            cur = self.lower_stmts(&mut fn_, body_entry, &body[..body.len() - 1], &mut env, poll_sym, false);
            let tail = &body[body.len() - 1];
            let cases: Vec<&MatchCase> = tail
                .cases
                .iter()
                .collect();
            let (merge_bb, res_slot) = self.lower_match(
                &mut fn_,
                cur,
                tail.expr.as_deref(),
                &cases,
                &mut env,
                poll_sym,
                true,
            );
            let res_slot = res_slot.unwrap();
            let rv = self.load_slot(&mut fn_, merge_bb, &res_slot, Some(&tail.span));
            self.store_slot(&mut fn_, merge_bb, &result_slot, rv, Some(&tail.span));
            self.set_term(
                &mut fn_,
                merge_bb,
                jobj(vec![("kind", jstr("jump")), ("to", jint(done_bb))]),
            );
            cur = merge_bb;
        } else {
            cur = self.lower_stmts(&mut fn_, body_entry, body, &mut env, poll_sym, true);
            if let Some(c) = self.cur {
                cur = c;
            }
        }
        if fn_.block(cur).map(|b| &b.term) == Some(&Json::Null) {
            let nv = self.const_(&mut fn_, cur, Json::Null, Some(&decl.span));
            self.store_slot(&mut fn_, cur, &result_slot, nv, Some(&decl.span));
            self.set_term(
                &mut fn_,
                cur,
                jobj(vec![("kind", jstr("jump")), ("to", jint(done_bb))]),
            );
        }
        let sites = self.async_ctx.as_ref().unwrap().sites.clone();
        self.async_ctx = None;
        // done block: record result on the task, return (driver reads task)
        let treg = self.load_slot(&mut fn_, done_bb, &task_slot, Some(&decl.span));
        let rreg = self.load_slot(&mut fn_, done_bb, &result_slot, Some(&decl.span));
        self.emit(
            &mut fn_,
            done_bb,
            inst(vec![
                ("op", jstr("taskdone")),
                ("obj", jint(treg)),
                ("src", jint(rreg)),
                ("span", span_json(&decl.span)),
            ]),
        );
        let nv = self.const_(&mut fn_, done_bb, Json::Null, Some(&decl.span));
        self.set_term(
            &mut fn_,
            done_bb,
            jobj(vec![("kind", jstr("ret")), ("val", jint(nv))]),
        );
        // entry: reload every slot from the task, then dispatch on state
        let treg0 = self.load_slot(&mut fn_, entry, &task_slot, Some(&decl.span));
        for slot in fn_.slots.clone() {
            let v = self.fresh_val(&mut fn_);
            self.emit(
                &mut fn_,
                entry,
                inst(vec![
                    ("op", jstr("taskget")),
                    ("dst", jint(v)),
                    ("obj", jint(treg0)),
                    ("name", jstr(&slot)),
                    ("span", span_json(&decl.span)),
                ]),
            );
            self.store_slot(&mut fn_, entry, &slot, v, Some(&decl.span));
        }
        let sreg = self.load_slot(&mut fn_, entry, &state_slot, Some(&decl.span));
        let mut cur_test = entry;
        for (idx, hot_bb) in sites.iter().enumerate() {
            let c = self.const_(&mut fn_, cur_test, Json::Int(idx as i128 + 1), Some(&decl.span));
            let eq = self.fresh_val(&mut fn_);
            self.emit(
                &mut fn_,
                cur_test,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(eq)),
                    ("bin", jstr("==")),
                    ("a", jint(sreg)),
                    ("b", jint(c)),
                    ("span", span_json(&decl.span)),
                ]),
            );
            let nxt = self.new_block(&mut fn_);
            self.set_term(
                &mut fn_,
                cur_test,
                jobj(vec![
                    ("kind", jstr("branch")),
                    ("cond", jint(eq)),
                    ("then", jint(*hot_bb)),
                    ("else", jint(nxt)),
                ]),
            );
            cur_test = nxt;
        }
        self.set_term(
            &mut fn_,
            cur_test,
            jobj(vec![("kind", jstr("jump")), ("to", jint(body_entry))]),
        );
        self.fns.push((poll_sym.to_string(), fn_));
        (param_names, task_slot, state_slot)
    }

    fn _lower_await_site(
        &mut self,
        fn_: &mut RirFn,
        cur: i64,
        expr: &Expr,
        env: &Env,
        _sym: &str,
    ) -> i64 {
        let sp = expr.span.clone();
        let operand = expr.a.as_deref();
        let site_id = self.async_ctx.as_ref().unwrap().sites.len() as i64 + 1;
        let hot_bb = self.new_block(fn_);
        let cont_bb = self.new_block(fn_);
        let susp_bb = self.new_block(fn_);
        self.async_ctx.as_mut().unwrap().sites.push(hot_bb);
        let res_slot = self.fresh_slot(fn_, &format!("__await{}", site_id), "arc");
        let task_slot = self.async_ctx.as_ref().unwrap().task_slot.clone();
        let state_slot = self.async_ctx.as_ref().unwrap().state_slot.clone();

        let emit_check = |lw: &mut Lowerer, fn_: &mut RirFn, blk: i64| {
            let treg = lw.load_slot(fn_, blk, &task_slot, Some(&sp));
            let oreg = match operand {
                Some(o) if o.kind == "var" && env_has(env, &expr_name(o)) => {
                    let slot = env_get(env, &expr_name(o)).unwrap();
                    lw.load_slot(fn_, blk, &slot, Some(&sp))
                }
                _ => lw.const_(fn_, blk, Json::Null, Some(&sp)),
            };
            let dst = lw.fresh_val(fn_);
            let rdy = lw.fresh_val(fn_);
            lw.emit(
                fn_,
                blk,
                inst(vec![
                    ("op", jstr("taskcheck")),
                    ("dst", jint(dst)),
                    ("ready", jint(rdy)),
                    ("obj", jint(oreg)),
                    ("task", jint(treg)),
                    ("span", span_json(&sp)),
                ]),
            );
            lw.store_slot(fn_, blk, &res_slot, dst, Some(&sp));
            lw.set_term(
                fn_,
                blk,
                jobj(vec![
                    ("kind", jstr("branch")),
                    ("cond", jint(rdy)),
                    ("then", jint(cont_bb)),
                    ("else", jint(susp_bb)),
                ]),
            );
        };
        emit_check(self, fn_, cur);
        emit_check(self, fn_, hot_bb);
        // suspend: persist state + every slot created so far, then return
        let sv = self.const_(fn_, susp_bb, Json::Int(site_id as i128), Some(&sp));
        self.store_slot(fn_, susp_bb, &state_slot, sv, Some(&sp));
        let treg_s = self.load_slot(fn_, susp_bb, &task_slot, Some(&sp));
        for slot in fn_.slots.clone() {
            let v = self.load_slot(fn_, susp_bb, &slot, Some(&sp));
            self.emit(
                fn_,
                susp_bb,
                inst(vec![
                    ("op", jstr("taskset")),
                    ("obj", jint(treg_s)),
                    ("name", jstr(&slot)),
                    ("src", jint(v)),
                    ("span", span_json(&sp)),
                ]),
            );
        }
        let nv = self.const_(fn_, susp_bb, Json::Null, Some(&sp));
        self.set_term(
            fn_,
            susp_bb,
            jobj(vec![("kind", jstr("ret")), ("val", jint(nv))]),
        );
        self.cur = Some(cont_bb);
        self.load_slot(fn_, cont_bb, &res_slot, Some(&sp))
    }

    fn lower_fn(
        &mut self,
        mod_name: &str,
        decl: &FnDef,
        env_seed: Option<&Env>,
        symbol: Option<&str>,
        is_lambda: bool,
    ) {
        let sym = symbol
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{}::{}", mod_name, decl.name));
        let mut fn_ = RirFn::new_fn(&sym, decl.params.iter().map(|p| p.name.clone()).collect());
        let entry = self.new_block(&mut fn_);
        fn_.entry = entry;
        let mut env: Env = Vec::new();
        if let Some(seed) = env_seed {
            env = seed.clone();
        }
        let mut param_slots = Vec::new();
        for p in &decl.params {
            let mode = self.param_mode(&sym, p);
            let slot = self.fresh_slot(&mut fn_, &p.name, &mode);
            env_set(&mut env, &p.name, &slot);
            param_slots.push(slot);
        }
        fn_.param_slots = param_slots;
        let mut cur = entry;
        self.cur = Some(entry);
        let mut contract_snaps: Option<Vec<String>> = None;
        if decl.kind == "fn"
            && !decl.is_async
            && !decl.is_extern
            && (!decl.reqs.is_empty() || !decl.enss.is_empty())
        {
            contract_snaps = Some(self._lower_contract_entry(&mut fn_, entry, &mut env, &sym, decl));
        }
        let body = &decl.body;
        if !body.is_empty()
            && body[body.len() - 1].kind == "match"
            && !is_lambda
            && decl.kind == "fn"
        {
            cur = self.lower_stmts(&mut fn_, cur, &body[..body.len() - 1], &mut env, &sym, false);
            let tail = &body[body.len() - 1];
            let cases: Vec<&MatchCase> = tail.cases.iter().collect();
            let (merge_bb, res_slot) =
                self.lower_match(&mut fn_, cur, tail.expr.as_deref(), &cases, &mut env, &sym, true);
            let res_slot = res_slot.unwrap();
            let rv = self.load_slot(&mut fn_, merge_bb, &res_slot, Some(&tail.span));
            self.set_term(
                &mut fn_,
                merge_bb,
                jobj(vec![("kind", jstr("ret")), ("val", jint(rv))]),
            );
            cur = merge_bb;
        } else {
            cur = self.lower_stmts(&mut fn_, cur, body, &mut env, &sym, true);
        }
        if fn_.block(cur).map(|b| &b.term) == Some(&Json::Null) {
            let none_v = self.const_(&mut fn_, cur, Json::Null, None);
            self.set_term(
                &mut fn_,
                cur,
                jobj(vec![("kind", jstr("ret")), ("val", jint(none_v))]),
            );
        }
        if let Some(snaps) = &contract_snaps {
            if !decl.enss.is_empty() {
                self._lower_contract_exit(&mut fn_, &env, &sym, decl, snaps);
            }
        }
        self.fns.push((sym, fn_));
    }

    // -------------------------------------------------------- contracts
    fn _collect_old_inners(&self, exprs: &[Expr]) -> Vec<Expr> {
        fn walk(e: &Expr, out: &mut Vec<Expr>) {
            if e.kind == "old" {
                if let Some(ExprItem::Expr(x)) = e.items.first() {
                    out.push(x.clone());
                }
                return;
            }
            each_child(e, &mut |c| {
                walk(c, out);
                true
            });
        }
        let mut out = Vec::new();
        for e in exprs {
            walk(e, &mut out);
        }
        out
    }

    fn _rewrite_old(&self, e: &Expr, counter: &mut i64) -> Expr {
        if e.kind == "old" {
            let i = *counter;
            *counter += 1;
            let mut n = e.clone();
            n.kind = "var".to_string();
            n.value = ExprValue::Name(format!("__oldsnap{}", i));
            n.items = Vec::new();
            n.a = None;
            n.b = None;
            return n;
        }
        let mut n = e.clone();
        if let Some(a) = &e.a {
            n.a = Some(Box::new(self._rewrite_old(a, counter)));
        }
        if let Some(b) = &e.b {
            n.b = Some(Box::new(self._rewrite_old(b, counter)));
        }
        n.items = e
            .items
            .iter()
            .map(|it| match it {
                ExprItem::Expr(x) => ExprItem::Expr(self._rewrite_old(x, counter)),
                ExprItem::Pair(k, v) => ExprItem::Pair(
                    Box::new(self._rewrite_old(k, counter)),
                    Box::new(self._rewrite_old(v, counter)),
                ),
                ExprItem::Case(mc) => {
                    let mut mc2 = mc.clone();
                    if let CasePayload::Expr(p) = &mc.payload {
                        mc2.payload =
                            CasePayload::Expr(Box::new(self._rewrite_old(p, counter)));
                    }
                    ExprItem::Case(mc2)
                }
            })
            .collect();
        if let Some(bd) = &e.body {
            n.body = Some(Box::new(self._rewrite_old(bd, counter)));
        }
        n
    }

    fn _lower_contract_entry(
        &mut self,
        fn_: &mut RirFn,
        entry: i64,
        env: &mut Env,
        sym: &str,
        decl: &FnDef,
    ) -> Vec<String> {
        let tmp = self.new_block(fn_);
        self.cur = Some(tmp);
        for r in &decl.reqs {
            let hname = self._make_contract_helper(r, env, sym);
            let v = self._emit_contract_call(fn_, tmp, &hname, env, &r.span);
            let c = self.cur.unwrap_or(tmp);
            self.emit(
                fn_,
                c,
                inst(vec![
                    ("op", jstr("contractcheck")),
                    ("kind", jstr("req")),
                    ("val", jint(v)),
                    ("span", span_json(&r.span)),
                ]),
            );
        }
        let mut snaps: Vec<String> = Vec::new();
        for (i, inner) in self._collect_old_inners(&decl.enss).iter().enumerate() {
            let c0 = self.cur.unwrap();
            let rv = self.lower_expr(fn_, c0, inner, env, sym, false);
            let dst = self.fresh_val(fn_);
            let c1 = self.cur.unwrap();
            self.emit(
                fn_,
                c1,
                inst(vec![
                    ("op", jstr("snapcopy")),
                    ("dst", jint(dst)),
                    ("src", jint(rv)),
                ]),
            );
            let slot = self.fresh_slot(fn_, &format!("__oldsnap{}", i), "arc");
            let c2 = self.cur.unwrap();
            let isp = inner.span.clone();
            self.store_slot(fn_, c2, &slot, dst, Some(&isp));
            snaps.push(slot);
        }
        // splice tmp block insts to the front of entry, drop tmp
        let tmp_insts: Vec<Json> = match fn_.blocks.iter().position(|(b, _)| *b == tmp) {
            Some(pos) => fn_.blocks.remove(pos).1.insts,
            None => Vec::new(),
        };
        let eblk = fn_.block_mut(entry);
        let mut merged = tmp_insts;
        merged.extend(eblk.insts.drain(..));
        eblk.insts = merged;
        self.cur = Some(entry);
        snaps
    }

    fn _make_contract_helper(&mut self, expr: &Expr, env: &Env, sym: &str) -> String {
        let hname = format!("{}::__contract_{}", sym, self.contract_counter);
        self.contract_counter += 1;
        let seed_env = env.clone();
        let mut hfn = RirFn::new_fn(&hname, Vec::new());
        let entry = self.new_block(&mut hfn);
        hfn.entry = entry;
        let saved_cur = self.cur;
        let saved_mode = self.contract_mode;
        self.contract_mode = true;
        self.cur = Some(entry);
        let mut seed = seed_env;
        let val = self.lower_expr(&mut hfn, entry, expr, &mut seed, &hname, false);
        let last = self.cur.unwrap_or(entry);
        self.contract_mode = saved_mode;
        self.cur = saved_cur;
        self.set_term(
            &mut hfn,
            last,
            jobj(vec![("kind", jstr("ret")), ("val", jint(val))]),
        );
        self.fns.push((hname.clone(), hfn));
        hname
    }

    fn _emit_contract_call(
        &mut self,
        fn_: &mut RirFn,
        cur: i64,
        hname: &str,
        env: &Env,
        span: &Span,
    ) -> i64 {
        let mut captures: Vec<(String, Json)> = Vec::new();
        for (_name, slot) in env {
            let v = self.load_slot(fn_, cur, slot, Some(span));
            captures.push((slot.clone(), jint(v)));
        }
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("closure")),
                ("dst", jint(dst)),
                ("fn", jstr(hname)),
                ("captures", Json::Object(captures)),
                ("span", span_json(span)),
            ]),
        );
        let res = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("callval")),
                ("dst", jint(res)),
                ("fn", jint(dst)),
                ("args", Json::Array(vec![])),
                ("propagate", Json::Bool(false)),
                ("span", span_json(span)),
            ]),
        );
        res
    }

    fn _lower_sc_binop(
        &mut self,
        fn_: &mut RirFn,
        cur_in: i64,
        expr: &Expr,
        env: &mut Env,
        sym: &str,
    ) -> i64 {
        let sp = &expr.span;
        let a = self.lower_expr(
            fn_,
            cur_in,
            expr.a.as_ref().expect("binop a"),
            env,
            sym,
            false,
        );
        let cur = self.cur.unwrap_or(cur_in);
        let res_slot = self.fresh_slot(fn_, "__scres", "arc");
        let else_bb = self.new_block(fn_);
        let rhs_bb = self.new_block(fn_);
        let join_bb = self.new_block(fn_);
        let (then_bb, else_target) = if expr_name(expr) == "and" {
            (rhs_bb, else_bb)
        } else {
            (else_bb, rhs_bb)
        };
        self.set_term(
            fn_,
            cur,
            jobj(vec![
                ("kind", jstr("branch")),
                ("cond", jint(a)),
                ("then", jint(then_bb)),
                ("else", jint(else_target)),
            ]),
        );
        self.store_slot(fn_, else_bb, &res_slot, a, Some(sp));
        self.set_term(
            fn_,
            else_bb,
            jobj(vec![("kind", jstr("jump")), ("to", jint(join_bb))]),
        );
        self.cur = Some(rhs_bb);
        let b = self.lower_expr(
            fn_,
            rhs_bb,
            expr.b.as_ref().expect("binop b"),
            env,
            sym,
            false,
        );
        let rhs_last = self.cur.unwrap_or(rhs_bb);
        self.store_slot(fn_, rhs_last, &res_slot, b, Some(sp));
        self.set_term(
            fn_,
            rhs_last,
            jobj(vec![("kind", jstr("jump")), ("to", jint(join_bb))]),
        );
        self.cur = Some(join_bb);
        self.load_slot(fn_, join_bb, &res_slot, Some(sp))
    }

    fn _lower_contract_exit(
        &mut self,
        fn_: &mut RirFn,
        env: &Env,
        sym: &str,
        decl: &FnDef,
        snaps: &[String],
    ) {
        let mut counter: i64 = 0;
        let rewritten: Vec<Expr> = decl
            .enss
            .iter()
            .map(|e| self._rewrite_old(e, &mut counter))
            .collect();
        let res_slot = self.fresh_slot(fn_, "__res", "arc");
        let mut env2 = env.clone();
        env_set(&mut env2, "res", &res_slot);
        for (i, s) in snaps.iter().enumerate() {
            env_set(&mut env2, &format!("__oldsnap{}", i), s);
        }
        let mut helpers: Vec<String> = Vec::new();
        for e in &rewritten {
            helpers.push(self._make_contract_helper(e, &env2, sym));
        }
        let mut bids: Vec<i64> = fn_.blocks.iter().map(|(b, _)| *b).collect();
        bids.sort_unstable();
        for bid in bids {
            let term = fn_.block(bid).unwrap().term.clone();
            let is_ret = matches!(&term, Json::Object(p) if p.iter().any(|(k,v)| k=="kind" && *v==Json::Str("ret".into())));
            if !is_ret {
                continue;
            }
            self.cur = Some(bid);
            let term_val = match &term {
                Json::Object(p) => p
                    .iter()
                    .find(|(k, _)| k == "val")
                    .map(|(_, v)| v.clone()),
                _ => None,
            };
            let rv = match &term_val {
                Some(Json::Int(i)) => *i as i64,
                _ => self.const_(fn_, bid, Json::Null, None),
            };
            self.store_slot(fn_, bid, &res_slot, rv, Some(&decl.span));
            for (e, hname) in rewritten.iter().zip(helpers.iter()) {
                let v = self._emit_contract_call(fn_, bid, hname, &env2, &e.span);
                let c1 = self.cur.unwrap_or(bid);
                self.emit(
                    fn_,
                    c1,
                    inst(vec![
                        ("op", jstr("contractcheck")),
                        ("kind", jstr("ens")),
                        ("val", jint(v)),
                        ("span", span_json(&e.span)),
                    ]),
                );
            }
            self.cur = Some(bid);
        }
    }

    fn lower_lambda(
        &mut self,
        fn_: &mut RirFn,
        cur: i64,
        expr: &Expr,
        env: &Env,
        sym: &str,
    ) -> i64 {
        let lname = format!("{}::__lambda_{}", sym, self.lambda_counter);
        self.lambda_counter += 1;
        let seed_env = env.clone();
        let mut captures: Vec<(String, Json)> = Vec::new();
        for (_name, slot) in &seed_env {
            let v = self.load_slot(fn_, cur, slot, Some(&expr.span));
            captures.push((slot.clone(), jint(v)));
        }
        let mut lfn = RirFn::new_fn(
            &lname,
            expr.params.iter().map(|p| p.name.clone()).collect(),
        );
        let entry = self.new_block(&mut lfn);
        lfn.entry = entry;
        let mut lenv = seed_env.clone();
        let mut param_slots = Vec::new();
        for p in &expr.params {
            let mode = own_mode(&p.own);
            let slot = self.fresh_slot(&mut lfn, &p.name, mode);
            env_set(&mut lenv, &p.name, &slot);
            param_slots.push(slot);
        }
        lfn.param_slots = param_slots;
        let saved_cur = self.cur;
        self.cur = Some(entry);
        let body = expr.body.as_ref().expect("lambda body");
        let val = self.lower_expr(&mut lfn, entry, body, &mut lenv, &lname, false);
        self.cur = saved_cur;
        self.set_term(
            &mut lfn,
            entry,
            jobj(vec![("kind", jstr("ret")), ("val", jint(val))]),
        );
        self.fns.push((lname.clone(), lfn));
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("closure")),
                ("dst", jint(dst)),
                ("fn", jstr(&lname)),
                ("captures", Json::Object(captures)),
                ("span", span_json(&expr.span)),
            ]),
        );
        dst
    }

    // ------------------------------------------------------------ stmts
    fn lower_stmts(
        &mut self,
        fn_: &mut RirFn,
        cur_in: i64,
        stmts: &[Stmt],
        env: &mut Env,
        sym: &str,
        restore: bool,
    ) -> i64 {
        self.cur = Some(cur_in);
        let snap = env.clone();
        let mut cur = cur_in;
        for st in stmts {
            cur = self.lower_stmt(fn_, cur, st, env, sym);
            if let Some(c) = self.cur {
                cur = c;
            }
            if fn_.block(cur).map(|b| &b.term) != Some(&Json::Null) {
                cur = self.new_block(fn_);
                self.cur = Some(cur);
            }
        }
        if restore {
            *env = snap;
        }
        cur
    }

    fn lower_block_value(
        &mut self,
        fn_: &mut RirFn,
        cur_in: i64,
        stmts: &[Stmt],
        env: &mut Env,
        sym: &str,
    ) -> (i64, i64) {
        let mut cur = cur_in;
        let mut last_val: Option<i64> = None;
        for (i, st) in stmts.iter().enumerate() {
            if i == stmts.len() - 1 && st.kind == "expr" {
                let e = st.expr.as_ref().expect("expr stmt");
                last_val = Some(self.lower_expr(fn_, cur, e, env, sym, false));
            } else {
                cur = self.lower_stmt(fn_, cur, st, env, sym);
                if let Some(c) = self.cur {
                    cur = c;
                }
                if fn_.block(cur).map(|b| &b.term) != Some(&Json::Null) {
                    cur = self.new_block(fn_);
                    self.cur = Some(cur);
                }
            }
        }
        let v = match last_val {
            Some(v) => v,
            None => self.const_(fn_, cur, Json::Null, None),
        };
        (cur, v)
    }

    fn lower_stmt(&mut self, fn_: &mut RirFn, cur_in: i64, st: &Stmt, env: &mut Env, sym: &str) -> i64 {
        let mut cur = cur_in;
        if let Some(c) = self.cur {
            cur = c;
        }
        let k = st.kind.as_str();
        if k == "let" {
            let val = self.lower_expr(fn_, cur, st.expr.as_ref().expect("let expr"), env, sym, false);
            if let Some(c) = self.cur {
                cur = c;
            }
            let mode = own_mode(&st.own);
            let slot = self.fresh_slot(fn_, &st.name, mode);
            env_set(env, &st.name, &slot);
            self.store_slot(fn_, cur, &slot, val, Some(&st.span));
            // runtime refined-constructor check for alias-typed lets
            if let Some(ty) = &st.ty {
                if let Some(Ty::Refined(base, (lo, hi), min_len, _name)) =
                    self.prog.refined.get(&ty.name)
                {
                    let is_int = matches!(**base, Ty::Int(..));
                    self.emit(
                        fn_,
                        cur,
                        inst(vec![
                            ("op", jstr("refine")),
                            ("src", jint(val)),
                            ("name", jstr(&ty.name)),
                            (
                                "lo",
                                if is_int { Json::Int(*lo) } else { Json::Null },
                            ),
                            (
                                "hi",
                                if is_int { Json::Int(*hi) } else { Json::Null },
                            ),
                            ("min_len", Json::Int(*min_len)),
                            ("span", span_json(&st.span)),
                        ]),
                    );
                }
            }
            return cur;
        }
        if k == "ret" {
            if self.async_ctx.is_some() {
                let done_bb = self.async_ctx.as_ref().unwrap().done_bb;
                let result_slot = self.async_ctx.as_ref().unwrap().result_slot.clone();
                let v = match &st.expr {
                    None => self.const_(fn_, cur, Json::Null, Some(&st.span)),
                    Some(e) => {
                        let v = self.lower_expr(fn_, cur, e, env, sym, false);
                        if let Some(c) = self.cur {
                            cur = c;
                        }
                        v
                    }
                };
                self.store_slot(fn_, cur, &result_slot, v, Some(&st.span));
                if fn_.block(cur).map(|b| &b.term) == Some(&Json::Null) {
                    self.set_term(
                        fn_,
                        cur,
                        jobj(vec![("kind", jstr("jump")), ("to", jint(done_bb))]),
                    );
                }
                return cur;
            }
            match &st.expr {
                None => {
                    self.set_term(
                        fn_,
                        cur,
                        jobj(vec![("kind", jstr("ret")), ("val", Json::Null)]),
                    );
                }
                Some(e) => {
                    let v = self.lower_expr(fn_, cur, e, env, sym, false);
                    if let Some(c) = self.cur {
                        cur = c;
                    }
                    self.set_term(
                        fn_,
                        cur,
                        jobj(vec![("kind", jstr("ret")), ("val", jint(v))]),
                    );
                }
            }
            return cur;
        }
        if k == "expr" {
            let e = st.expr.as_ref().expect("expr stmt");
            self.lower_expr(fn_, cur, e, env, sym, false);
            return cur;
        }
        if k == "assert" {
            let v = self.lower_expr(fn_, cur, st.expr.as_ref().expect("assert expr"), env, sym, false);
            if let Some(c) = self.cur {
                cur = c;
            }
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("assert")),
                    ("cond", jint(v)),
                    ("span", span_json(&st.span)),
                ]),
            );
            return cur;
        }
        if k == "assign" {
            let val = self.lower_expr(fn_, cur, st.expr.as_ref().expect("assign expr"), env, sym, false);
            if let Some(c) = self.cur {
                cur = c;
            }
            let t = st.target.as_ref().expect("assign target");
            if t.kind == "var" {
                let slot = match env_get(env, &expr_name(t)) {
                    Some(s) => s,
                    None => {
                        let s = self.fresh_slot(fn_, &expr_name(t), "arc");
                        env_set(env, &expr_name(t), &s);
                        s
                    }
                };
                self.store_slot(fn_, cur, &slot, val, Some(&st.span));
            } else if t.kind == "field" {
                let obj = self.lower_expr(fn_, cur, t.a.as_ref().expect("field base"), env, sym, false);
                self.emit(
                    fn_,
                    cur,
                    inst(vec![
                        ("op", jstr("fieldset")),
                        ("obj", jint(obj)),
                        ("field", jstr(&expr_name(t))),
                        ("val", jint(val)),
                        ("span", span_json(&st.span)),
                    ]),
                );
            } else if t.kind == "index" {
                let arr = self.lower_expr(fn_, cur, t.a.as_ref().expect("index base"), env, sym, false);
                let idx = self.lower_expr(fn_, cur, t.b.as_ref().expect("index idx"), env, sym, false);
                self.emit(
                    fn_,
                    cur,
                    inst(vec![
                        ("op", jstr("indexset")),
                        ("arr", jint(arr)),
                        ("idx", jint(idx)),
                        ("val", jint(val)),
                        ("span", span_json(&st.span)),
                    ]),
                );
            }
            return cur;
        }
        if k == "if" {
            return self.lower_if(fn_, cur, st, env, sym);
        }
        if k == "while" {
            return self.lower_while(fn_, cur, st, env, sym);
        }
        if k == "for" {
            return self.lower_for(fn_, cur, st, env, sym);
        }
        if k == "with" {
            let cap = st.mock_eff.clone();
            let src = match &st.expr {
                Some(e) if e.kind == "call" && !e.items.is_empty() => {
                    match &e.items[0] {
                        ExprItem::Expr(x) => self.lower_expr(fn_, cur, x, env, sym, false),
                        _ => self.const_(fn_, cur, Json::Null, None),
                    }
                }
                _ => self.const_(fn_, cur, Json::Null, None),
            };
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("mockbegin")),
                    ("cap", jstr(&cap)),
                    ("src", jint(src)),
                    ("span", span_json(&st.span)),
                ]),
            );
            let ncur = self.lower_stmts(fn_, cur, &st.then, env, sym, true);
            if fn_.block(ncur).map(|b| &b.term) == Some(&Json::Null) {
                self.emit(
                    fn_,
                    ncur,
                    inst(vec![
                        ("op", jstr("mockend")),
                        ("cap", jstr(&cap)),
                        ("span", span_json(&st.span)),
                    ]),
                );
            }
            return ncur;
        }
        if k == "match" {
            let cases: Vec<&MatchCase> = st.cases.iter().collect();
            let (mcur, _) = self.lower_match(fn_, cur, st.expr.as_deref(), &cases, env, sym, false);
            return mcur;
        }
        cur
    }

    fn lower_if(&mut self, fn_: &mut RirFn, cur_in: i64, st: &Stmt, env: &mut Env, sym: &str) -> i64 {
        let mut cur = cur_in;
        let cond = self.lower_expr(fn_, cur, st.cond.as_ref().expect("if cond"), env, sym, false);
        if let Some(c) = self.cur {
            cur = c;
        }
        let then_bb = self.new_block(fn_);
        let else_bb = self.new_block(fn_);
        let merge_bb = self.new_block(fn_);
        self.set_term(
            fn_,
            cur,
            jobj(vec![
                ("kind", jstr("branch")),
                ("cond", jint(cond)),
                ("then", jint(then_bb)),
                ("else", jint(else_bb)),
            ]),
        );
        let tend = self.lower_stmts(fn_, then_bb, &st.then, env, sym, true);
        if fn_.block(tend).map(|b| &b.term) == Some(&Json::Null) {
            self.set_term(
                fn_,
                tend,
                jobj(vec![("kind", jstr("jump")), ("to", jint(merge_bb))]),
            );
        }
        let eend = self.lower_stmts(fn_, else_bb, &st.els, env, sym, true);
        if fn_.block(eend).map(|b| &b.term) == Some(&Json::Null) {
            self.set_term(
                fn_,
                eend,
                jobj(vec![("kind", jstr("jump")), ("to", jint(merge_bb))]),
            );
        }
        self.cur = Some(merge_bb);
        merge_bb
    }

    fn lower_while(&mut self, fn_: &mut RirFn, cur: i64, st: &Stmt, env: &mut Env, sym: &str) -> i64 {
        let header = self.new_block(fn_);
        let body_bb = self.new_block(fn_);
        let exit_bb = self.new_block(fn_);
        self.set_term(
            fn_,
            cur,
            jobj(vec![("kind", jstr("jump")), ("to", jint(header))]),
        );
        self.cur = Some(header);
        let mut header_cur = header;
        let cond = self.lower_expr(fn_, header, st.cond.as_ref().expect("while cond"), env, sym, false);
        if let Some(c) = self.cur {
            header_cur = c;
        }
        self.set_term(
            fn_,
            header_cur,
            jobj(vec![
                ("kind", jstr("branch")),
                ("cond", jint(cond)),
                ("then", jint(body_bb)),
                ("else", jint(exit_bb)),
            ]),
        );
        let bend = self.lower_stmts(fn_, body_bb, &st.then, env, sym, true);
        if fn_.block(bend).map(|b| &b.term) == Some(&Json::Null) {
            self.set_term(
                fn_,
                bend,
                jobj(vec![
                    ("kind", jstr("jump")),
                    ("to", jint(header_cur)),
                    ("back", Json::Bool(true)),
                ]),
            );
        }
        self.cur = Some(exit_bb);
        exit_bb
    }

    fn lower_for(&mut self, fn_: &mut RirFn, cur_in: i64, st: &Stmt, env: &mut Env, sym: &str) -> i64 {
        let mut cur = cur_in;
        let arr = self.lower_expr(fn_, cur, st.expr.as_ref().expect("for expr"), env, sym, false);
        if let Some(c) = self.cur {
            cur = c;
        }
        let arr_slot = self.fresh_slot(fn_, "__arr", "arc");
        self.store_slot(fn_, cur, &arr_slot, arr, None);
        let idx_slot = self.fresh_slot(fn_, "__i", "arc");
        let zero = self.const_(fn_, cur, Json::Int(0), None);
        self.store_slot(fn_, cur, &idx_slot, zero, None);
        let header = self.new_block(fn_);
        let body_bb = self.new_block(fn_);
        let exit_bb = self.new_block(fn_);
        self.set_term(
            fn_,
            cur,
            jobj(vec![("kind", jstr("jump")), ("to", jint(header))]),
        );
        // header: i < len(arr)
        let av = self.load_slot(fn_, header, &arr_slot, None);
        let ln = self.fresh_val(fn_);
        self.emit(
            fn_,
            header,
            inst(vec![
                ("op", jstr("len")),
                ("dst", jint(ln)),
                ("obj", jint(av)),
            ]),
        );
        let iv = self.load_slot(fn_, header, &idx_slot, None);
        let cond = self.fresh_val(fn_);
        self.emit(
            fn_,
            header,
            inst(vec![
                ("op", jstr("binop")),
                ("dst", jint(cond)),
                ("bin", jstr("<")),
                ("a", jint(iv)),
                ("b", jint(ln)),
            ]),
        );
        self.set_term(
            fn_,
            header,
            jobj(vec![
                ("kind", jstr("branch")),
                ("cond", jint(cond)),
                ("then", jint(body_bb)),
                ("else", jint(exit_bb)),
            ]),
        );
        // body
        let var_slot = self.fresh_slot(fn_, &st.var, "arc");
        let mut benv = env.clone();
        env_set(&mut benv, &st.var, &var_slot);
        let av2 = self.load_slot(fn_, body_bb, &arr_slot, None);
        let iv2 = self.load_slot(fn_, body_bb, &idx_slot, None);
        let elem = self.fresh_val(fn_);
        self.emit(
            fn_,
            body_bb,
            inst(vec![
                ("op", jstr("indexget")),
                ("dst", jint(elem)),
                ("arr", jint(av2)),
                ("idx", jint(iv2)),
                ("elided", Json::Bool(true)),
            ]),
        );
        self.store_slot(fn_, body_bb, &var_slot, elem, None);
        let bend = self.lower_stmts(fn_, body_bb, &st.then, &mut benv, sym, true);
        if fn_.block(bend).map(|b| &b.term) == Some(&Json::Null) {
            let iv3 = self.load_slot(fn_, bend, &idx_slot, None);
            let one = self.const_(fn_, bend, Json::Int(1), None);
            let nv = self.fresh_val(fn_);
            self.emit(
                fn_,
                bend,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(nv)),
                    ("bin", jstr("+")),
                    ("a", jint(iv3)),
                    ("b", jint(one)),
                ]),
            );
            self.store_slot(fn_, bend, &idx_slot, nv, None);
            self.set_term(
                fn_,
                bend,
                jobj(vec![
                    ("kind", jstr("jump")),
                    ("to", jint(header)),
                    ("back", Json::Bool(true)),
                ]),
            );
        }
        for (kk, vv) in &benv {
            if kk != &st.var {
                env_set(env, kk, vv);
            }
        }
        self.cur = Some(exit_bb);
        exit_bb
    }

    fn lower_match(
        &mut self,
        fn_: &mut RirFn,
        cur_in: i64,
        subject_expr: Option<&Expr>,
        cases: &[&MatchCase],
        env: &mut Env,
        sym: &str,
        want_value: bool,
    ) -> (i64, Option<String>) {
        let mut cur = cur_in;
        if let Some(c) = self.cur {
            cur = c;
        }
        let discr = match subject_expr {
            Some(e) => self.lower_expr(fn_, cur, e, env, sym, false),
            None => self.const_(fn_, cur, Json::Null, None),
        };
        let merge_bb = self.new_block(fn_);
        let res_slot: Option<String> = if want_value {
            Some(self.fresh_slot(fn_, "__matchres", "arc"))
        } else {
            None
        };
        let mut test_cur = cur;
        for (idx, case) in cases.iter().enumerate() {
            let case_bb = self.new_block(fn_);
            let next_bb = if idx + 1 < cases.len() {
                self.new_block(fn_)
            } else {
                merge_bb
            };
            let pat = &case.pattern;
            let tv = self.pattern_test(fn_, test_cur, discr, pat);
            match tv {
                None => {
                    self.set_term(
                        fn_,
                        test_cur,
                        jobj(vec![("kind", jstr("jump")), ("to", jint(case_bb))]),
                    );
                }
                Some(tv) => {
                    self.set_term(
                        fn_,
                        test_cur,
                        jobj(vec![
                            ("kind", jstr("branch")),
                            ("cond", jint(tv)),
                            ("then", jint(case_bb)),
                            ("else", jint(next_bb)),
                        ]),
                    );
                }
            }
            // case body
            let mut cenv = env.clone();
            if pat.kind == "bind" || pat.kind == "variant" {
                let pkind = if pat.kind == "variant" {
                    self.checker.pattern_kinds.get(&pat.span.start).cloned()
                } else {
                    None
                };
                let is_payload_bind = pat.kind == "variant"
                    && !pat.args.is_empty()
                    && pat.args[0].kind == "bind"
                    && matches!(
                        pkind.as_deref(),
                        Some("result_ok")
                            | Some("result_err")
                            | Some("opt_some")
                            | Some("enum_payload")
                    );
                if is_payload_bind {
                    let subname = pat_name(&pat.args[0]);
                    let bslot = self.fresh_slot(fn_, &subname, "arc");
                    let pval = if pkind.as_deref() == Some("opt_some") {
                        discr
                    } else {
                        let pv = self.fresh_val(fn_);
                        self.emit(
                            fn_,
                            case_bb,
                            inst(vec![
                                ("op", jstr("fieldget")),
                                ("dst", jint(pv)),
                                ("obj", jint(discr)),
                                ("field", jstr("value")),
                                ("span", span_json(&pat.span)),
                            ]),
                        );
                        pv
                    };
                    self.store_slot(fn_, case_bb, &bslot, pval, Some(&pat.span));
                    env_set(&mut cenv, &subname, &bslot);
                } else {
                    let base = if pat.kind == "bind" {
                        pat_name(pat)
                    } else {
                        "__pat".to_string()
                    };
                    let bslot = self.fresh_slot(fn_, &base, "arc");
                    self.store_slot(fn_, case_bb, &bslot, discr, Some(&pat.span));
                    if pat.kind == "bind" {
                        env_set(&mut cenv, &pat_name(pat), &bslot);
                    }
                }
            }
            // pin the cursor to the case block (mirrors rir.py)
            self.cur = Some(case_bb);
            let end: i64;
            match &case.payload {
                CasePayload::Block(stmts) => {
                    if want_value {
                        let (bend, cval) =
                            self.lower_block_value(fn_, case_bb, stmts, &mut cenv, sym);
                        self.store_slot(fn_, bend, res_slot.as_ref().unwrap(), cval, None);
                        end = bend;
                    } else {
                        end = self.lower_stmts(fn_, case_bb, stmts, &mut cenv, sym, true);
                    }
                }
                CasePayload::Expr(payload) => {
                    let mut cenv2 = cenv.clone();
                    let cval = self.lower_expr(fn_, case_bb, payload, &mut cenv2, sym, false);
                    end = self.cur.unwrap_or(case_bb);
                    if want_value {
                        self.store_slot(fn_, end, res_slot.as_ref().unwrap(), cval, None);
                    }
                }
            }
            if fn_.block(end).map(|b| &b.term) == Some(&Json::Null) {
                self.set_term(
                    fn_,
                    end,
                    jobj(vec![("kind", jstr("jump")), ("to", jint(merge_bb))]),
                );
            }
            test_cur = next_bb;
        }
        if test_cur != merge_bb
            && fn_.block(test_cur).map(|b| &b.term) == Some(&Json::Null)
        {
            self.set_term(
                fn_,
                test_cur,
                jobj(vec![("kind", jstr("jump")), ("to", jint(merge_bb))]),
            );
        }
        self.cur = Some(merge_bb);
        (merge_bb, res_slot)
    }

    fn pattern_test(&self, fn_: &mut RirFn, cur: i64, discr: i64, pat: &Pattern) -> Option<i64> {
        if pat.kind == "wild" || pat.kind == "bind" {
            return None;
        }
        let pkind = self.checker.pattern_kinds.get(&pat.span.start).cloned();
        if pkind.as_deref() == Some("enum_payload") {
            // Tag test via the __enum_tag builtin: payload variants
            // are dicts {__type__, tag, value} but unit variants are
            // bare Enum values, so fieldget would trap E151 on the
            // latter. __enum_tag yields the tag string or None.
            let tagv = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("call")),
                    ("dst", jint(tagv)),
                    ("callee", jstr("__enum_tag")),
                    ("args", Json::Array(vec![jint(discr)])),
                    ("span", span_json(&pat.span)),
                ]),
            );
            let cv = self.const_(fn_, cur, jstr(&pat_name(pat)), Some(&pat.span));
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(dst)),
                    ("bin", jstr("==")),
                    ("a", jint(tagv)),
                    ("b", jint(cv)),
                    ("span", span_json(&pat.span)),
                ]),
            );
            return Some(dst);
        }
        if matches!(pkind.as_deref(), Some("result_ok") | Some("result_err")) {
            let tagv = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("fieldget")),
                    ("dst", jint(tagv)),
                    ("obj", jint(discr)),
                    ("field", jstr("tag")),
                    ("span", span_json(&pat.span)),
                ]),
            );
            let cv = self.const_(
                fn_,
                cur,
                jstr(if pkind.as_deref() == Some("result_ok") {
                    "Ok"
                } else {
                    "Err"
                }),
                Some(&pat.span),
            );
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(dst)),
                    ("bin", jstr("==")),
                    ("a", jint(tagv)),
                    ("b", jint(cv)),
                    ("span", span_json(&pat.span)),
                ]),
            );
            return Some(dst);
        }
        if pkind.as_deref() == Some("opt_some") {
            let cv = self.const_(fn_, cur, Json::Null, Some(&pat.span));
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(dst)),
                    ("bin", jstr("!=")),
                    ("a", jint(discr)),
                    ("b", jint(cv)),
                    ("span", span_json(&pat.span)),
                ]),
            );
            return Some(dst);
        }
        let cv = if pat.kind == "variant" {
            self.const_(
                fn_,
                cur,
                Json::Array(vec![jstr("__enum__"), jstr(&pat_name(pat))]),
                Some(&pat.span),
            )
        } else if pat.kind == "none" {
            self.const_(fn_, cur, Json::Null, Some(&pat.span))
        } else {
            self.const_(fn_, cur, const_val(&pat.value), Some(&pat.span))
        };
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("binop")),
                ("dst", jint(dst)),
                ("bin", jstr("==")),
                ("a", jint(discr)),
                ("b", jint(cv)),
                ("span", span_json(&pat.span)),
            ]),
        );
        Some(dst)
    }

    // ------------------------------------------------------------ exprs
    fn lower_expr(
        &mut self,
        fn_: &mut RirFn,
        cur_in: i64,
        expr: &Expr,
        env: &mut Env,
        sym: &str,
        propagate: bool,
    ) -> i64 {
        let mut cur = cur_in;
        if let Some(c) = self.cur {
            cur = c;
        }
        let k = expr.kind.as_str();
        let sp = &expr.span;
        if matches!(k, "int" | "float" | "str" | "bool") {
            return self.const_(fn_, cur, const_val(&expr.value), Some(sp));
        }
        if k == "none" {
            return self.const_(fn_, cur, Json::Null, Some(sp));
        }
        if k == "var" {
            let name = expr_name(expr);
            if let Some(slot) = env_get(env, &name) {
                return self.load_slot(fn_, cur, &slot, Some(sp));
            }
            if name.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
                return self.const_(
                    fn_,
                    cur,
                    Json::Array(vec![jstr("__enum__"), jstr(&name)]),
                    Some(sp),
                );
            }
            if name == "res" {
                if env_has(env, "res") {
                    let slot = env_get(env, "res").unwrap();
                    return self.load_slot(fn_, cur, &slot, Some(sp));
                }
                return self.const_(fn_, cur, Json::Null, Some(sp));
            }
            if let Some(fq) = self.prog.fn_by_short.get(&name).cloned() {
                let dst = self.fresh_val(fn_);
                self.emit(
                    fn_,
                    cur,
                    inst(vec![
                        ("op", jstr("closure")),
                        ("dst", jint(dst)),
                        ("fn", jstr(&fq)),
                        ("captures", Json::Object(Vec::new())),
                        ("span", span_json(&sp)),
                    ]),
                );
                return dst;
            }
            let slot = self.fresh_slot(fn_, &name, "arc");
            env_set(env, &name, &slot);
            return self.load_slot(fn_, cur, &slot, Some(sp));
        }
        if k == "paren" {
            return self.lower_expr(fn_, cur, expr.a.as_ref().expect("paren"), env, sym, propagate);
        }
        if k == "old" {
            if let Some(ExprItem::Expr(inner)) = expr.items.first() {
                if inner.kind == "var" && env_has(env, &expr_name(inner)) {
                    let slot = env_get(env, &expr_name(inner)).unwrap();
                    return self.load_slot(fn_, cur, &slot, Some(sp));
                }
            }
            return self.const_(fn_, cur, Json::Null, Some(sp));
        }
        if k == "list" {
            let n = expr.items.len() as i64;
            let dst = self.alloc(fn_, cur, 64 + 16 * n, "arc", Some(sp));
            let mut elems = Vec::new();
            for it in &expr.items {
                if let ExprItem::Expr(x) = it {
                    elems.push(jint(self.lower_expr(fn_, cur, x, env, sym, false)));
                }
            }
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("listlit")),
                    ("dst", jint(dst)),
                    ("elems", Json::Array(elems)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "dict" {
            let n = expr.items.len() as i64;
            let dst = self.alloc(fn_, cur, 64 + 32 * n, "arc", Some(sp));
            let mut pairs = Vec::new();
            for it in &expr.items {
                if let ExprItem::Pair(kk, vv) = it {
                    let kv = self.lower_expr(fn_, cur, kk, env, sym, false);
                    let vvv = self.lower_expr(fn_, cur, vv, env, sym, false);
                    pairs.push(Json::Array(vec![jint(kv), jint(vvv)]));
                }
            }
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("dictlit")),
                    ("dst", jint(dst)),
                    ("pairs", Json::Array(pairs)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "setlit" {
            let n = expr.items.len() as i64;
            let dst = self.alloc(fn_, cur, 64 + 32 * n, "arc", Some(sp));
            let tru = self.const_(fn_, cur, Json::Bool(true), Some(sp));
            let mut pairs = Vec::new();
            for it in &expr.items {
                if let ExprItem::Expr(x) = it {
                    let kv = self.lower_expr(fn_, cur, x, env, sym, false);
                    pairs.push(Json::Array(vec![jint(kv), jint(tru)]));
                }
            }
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("dictlit")),
                    ("dst", jint(dst)),
                    ("pairs", Json::Array(pairs)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "field" {
            let is_qual_variant = match expr.a.as_ref() {
                Some(base) if base.kind == "var" => {
                    let bname = expr_name(base);
                    let fname = expr_name(expr);
                    !env_has(env, &bname)
                        && self
                            .prog
                            .enums
                            .get(&bname)
                            .map(|vs| vs.iter().any(|v| v == &fname))
                            .unwrap_or(false)
                }
                _ => false,
            };
            if is_qual_variant {
                // qualified variant access: Color.Red == Red
                return self.const_(
                    fn_,
                    cur,
                    Json::Array(vec![jstr("__enum__"), jstr(&expr_name(expr))]),
                    Some(sp),
                );
            }
            let obj = self.lower_expr(fn_, cur, expr.a.as_ref().expect("field base"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("fieldget")),
                    ("dst", jint(dst)),
                    ("obj", jint(obj)),
                    ("field", jstr(&expr_name(expr))),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "index" {
            let arr = self.lower_expr(fn_, cur, expr.a.as_ref().expect("index base"), env, sym, false);
            let idx = self.lower_expr(fn_, cur, expr.b.as_ref().expect("index idx"), env, sym, false);
            let dst = self.fresh_val(fn_);
            let elided = self.checker.proven_safe.contains(&sp.start);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("indexget")),
                    ("dst", jint(dst)),
                    ("arr", jint(arr)),
                    ("idx", jint(idx)),
                    ("elided", Json::Bool(elided)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "binop" {
            if matches!(expr_name(expr).as_str(), "and" | "or") && self.contract_mode {
                return self._lower_sc_binop(fn_, cur, expr, env, sym);
            }
            let a = self.lower_expr(fn_, cur, expr.a.as_ref().expect("binop a"), env, sym, false);
            let b = self.lower_expr(fn_, cur, expr.b.as_ref().expect("binop b"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("binop")),
                    ("dst", jint(dst)),
                    ("bin", jstr(&expr_name(expr))),
                    ("a", jint(a)),
                    ("b", jint(b)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "unop" {
            let a = self.lower_expr(fn_, cur, expr.a.as_ref().expect("unop a"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("unop")),
                    ("dst", jint(dst)),
                    ("un", jstr(&expr_name(expr))),
                    ("a", jint(a)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "range" {
            let lo = self.lower_expr(fn_, cur, expr.a.as_ref().expect("range lo"), env, sym, false);
            let hi = self.lower_expr(fn_, cur, expr.b.as_ref().expect("range hi"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("range")),
                    ("dst", jint(dst)),
                    ("lo", jint(lo)),
                    ("hi", jint(hi)),
                    ("incl", Json::Bool(expr_name(expr) == "..=")),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "try" {
            let inner = expr.a.as_ref().expect("try inner");
            let saved = self.presult;
            self.presult = true;
            let v = self.lower_expr(fn_, cur, inner, env, sym, true);
            self.presult = saved;
            if let Some(c) = self.cur {
                cur = c;
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("resultunwrap")),
                    ("dst", jint(dst)),
                    ("src", jint(v)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "opt" {
            let inner = expr.a.as_ref().expect("opt inner");
            let v = self.lower_expr(fn_, cur, inner, env, sym, true);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("optprop")),
                    ("dst", jint(dst)),
                    ("src", jint(v)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "force" {
            let v = self.lower_expr(fn_, cur, expr.a.as_ref().expect("force inner"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("forceunwrap")),
                    ("dst", jint(dst)),
                    ("src", jint(v)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "hole" {
            return self.const_(fn_, cur, Json::Null, Some(sp));
        }
        if k == "lambda" {
            return self.lower_lambda(fn_, cur, expr, env, sym);
        }
        if k == "match" {
            let cases: Vec<&MatchCase> = expr
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Case(mc) => Some(mc),
                    _ => None,
                })
                .collect();
            let (merge_bb, res_slot) =
                self.lower_match(fn_, cur, expr.a.as_deref(), &cases, env, sym, true);
            return self.load_slot(fn_, merge_bb, &res_slot.unwrap(), Some(sp));
        }
        if k == "await" {
            if self.async_ctx.is_some() {
                return self._lower_await_site(fn_, cur, expr, env, sym);
            }
            let oreg = match &expr.a {
                Some(a) => self.lower_expr(fn_, cur, a, env, sym, false),
                None => self.const_(fn_, cur, Json::Null, Some(sp)),
            };
            if let Some(c) = self.cur {
                cur = c;
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("taskawait")),
                    ("dst", jint(dst)),
                    ("obj", jint(oreg)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if k == "par" {
            return self.lower_par(fn_, cur, expr, env, sym);
        }
        if k == "call" {
            return self.lower_call(fn_, cur, expr, env, sym, propagate);
        }
        self.const_(fn_, cur, Json::Null, Some(sp))
    }

    fn _generated_fn(&self, type_name: &str, suffix: &str) -> Option<String> {
        let want = format!("::{}__{}", type_name, suffix);
        for (mod_name, f) in &self.prog.modules {
            for it in &f.items {
                if let Item::Fn(fd) = it {
                    let q = format!("{}::{}", mod_name, fd.name);
                    if q.ends_with(&want) {
                        return Some(q);
                    }
                }
            }
        }
        None
    }

    fn _resolve_fn_name(&self, dotted: &str) -> Option<String> {
        if self.prog.fns.contains_key(dotted) {
            return Some(dotted.to_string());
        }
        let short = dotted.rsplit('.').next().unwrap_or(dotted);
        if let Some(q) = self.prog.fn_by_short.get(short) {
            return Some(q.clone());
        }
        let k = format!("std::{}", dotted);
        if self.prog.fns.contains_key(&k) {
            Some(k)
        } else {
            None
        }
    }

    fn resolve_callee(&self, expr: &Expr, env: &Env) -> (String, Option<String>) {
        let callee = match &expr.a {
            Some(c) => c,
            None => return ("value_expr".to_string(), None),
        };
        if callee.kind == "field" {
            let base = match &callee.a {
                Some(b) => b,
                None => return ("value_expr".to_string(), None),
            };
            let dotted = _dotted(callee);
            // static @derive constructor: Type.from_json(s) / Type.from_cli(a)
            if base.kind == "var"
                && !env_has(env, &expr_name(base))
                && (self.prog.struct_field_ty(&expr_name(base)).is_some()
                    || self.prog.enums.contains_key(&expr_name(base)))
                && matches!(expr_name(callee).as_str(), "from_json" | "from_cli" | "create_sql" | "insert_sql" | "from_row")
            {
                let suffix = expr_name(callee);
                if let Some(q) = self._generated_fn(&expr_name(base), &suffix) {
                    return ("fn".to_string(), Some(q));
                }
            }
            if base.kind == "var"
                && !env_has(env, &expr_name(base))
                && self
                    .prog
                    .enums
                    .values()
                    .any(|vs| vs.iter().any(|v| v == &expr_name(base)))
            {
                // bare variant literal receiver: Red.eq(...) is a
                // method call on the enum value, not a dotted builtin
                return ("method".to_string(), Some(expr_name(callee)));
            }
            let base_dotted = _dotted(base);
            if let Some(d) = &dotted {
                if base.kind == "var" && !env_has(env, &expr_name(base)) {
                    if let Some(q) = self._resolve_fn_name(d) {
                        return ("fn".to_string(), Some(q));
                    }
                    return ("builtin".to_string(), Some(d.clone()));
                }
            }
            if let Some(d) = &dotted {
                if let Some(bd) = &base_dotted {
                    if !bd.contains('.') {
                        if base.kind == "var" && !env_has(env, &expr_name(base)) {
                            return match self._resolve_fn_name(d) {
                                Some(q) => ("fn".to_string(), Some(q)),
                                None => ("builtin".to_string(), Some(d.clone())),
                            };
                        }
                    }
                }
            }
            return ("method".to_string(), Some(expr_name(callee)));
        }
        if callee.kind == "var" {
            let name = expr_name(callee);
            if env_has(env, &name) {
                return ("value".to_string(), Some(name));
            }
            if self.prog.struct_field_ty(&name).is_some()
                && self.prog.fn_by_short.get(&name).is_none()
            {
                return ("struct".to_string(), Some(name));
            }
            if let Some(q) = self._resolve_fn_name(&name) {
                return ("fn".to_string(), Some(q));
            }
            return ("builtin".to_string(), Some(name));
        }
        ("value_expr".to_string(), None)
    }

    fn lower_par(&mut self, fn_: &mut RirFn, cur_in: i64, expr: &Expr, env: &mut Env, sym: &str) -> i64 {
        let sp = expr.span.clone();
        let mut cur = cur_in;
        if let Some(c) = self.cur {
            cur = c;
        }
        let join_bb = self.new_block(fn_);
        let mut entries: Vec<i64> = Vec::new();
        for _ in &expr.items {
            entries.push(self.new_block(fn_));
        }
        let mut result_slots: Vec<String> = Vec::new();
        for i in 0..expr.items.len() {
            result_slots.push(self.fresh_slot(fn_, &format!("__par{}", i), "arc"));
        }
        let (begin_bb, begin_idx) = self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("parbegin")),
                ("tasks", Json::Array(vec![])),
                ("join", jint(join_bb)),
                ("span", span_json(&sp)),
            ]),
        );
        let tasks: Vec<Json> = entries
            .iter()
            .zip(result_slots.iter())
            .map(|(bb, slot)| {
                jobj(vec![
                    ("entry", jint(*bb)),
                    ("slot", jstr(slot)),
                ])
            })
            .collect();
        if let Json::Object(pairs) = &mut fn_.block_mut(begin_bb).insts[begin_idx] {
            for (k, v) in pairs.iter_mut() {
                if k == "tasks" {
                    *v = Json::Array(tasks.clone());
                }
            }
        }
        if !entries.is_empty() {
            self.set_term(
                fn_,
                cur,
                jobj(vec![("kind", jstr("jump")), ("to", jint(entries[0]))]),
            );
        }
        for (i, it) in expr.items.iter().enumerate() {
            self.cur = Some(entries[i]);
            let branch = match it {
                ExprItem::Expr(x) => x,
                _ => continue,
            };
            let val = self.lower_expr(fn_, entries[i], branch, env, sym, false);
            let end_bb = self.cur.unwrap_or(entries[i]);
            self.store_slot(fn_, end_bb, &result_slots[i], val, Some(&sp));
            let nxt = if i + 1 < entries.len() {
                entries[i + 1]
            } else {
                join_bb
            };
            if fn_.block(end_bb).map(|b| &b.term) == Some(&Json::Null) {
                self.set_term(
                    fn_,
                    end_bb,
                    jobj(vec![("kind", jstr("jump")), ("to", jint(nxt))]),
                );
            }
        }
        self.cur = Some(join_bb);
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            join_bb,
            inst(vec![
                ("op", jstr("parjoin")),
                ("dst", jint(dst)),
                ("slots", jstrs(&result_slots)),
                ("span", span_json(&sp)),
            ]),
        );
        dst
    }

    fn lower_call(
        &mut self,
        fn_: &mut RirFn,
        cur: i64,
        expr: &Expr,
        env: &mut Env,
        sym: &str,
        propagate: bool,
    ) -> i64 {
        let sp = &expr.span;
        let callee = expr.a.as_ref().expect("call callee");
        // Mutex(v) construction (level recorded by the checker)
        if callee.kind == "var" && expr_name(callee) == "Mutex" && !env_has(env, "Mutex") {
            let v = match expr.items.first() {
                Some(ExprItem::Expr(x)) => self.lower_expr(fn_, cur, x, env, sym, false),
                _ => self.const_(fn_, cur, Json::Null, Some(sp)),
            };
            let dst = self.fresh_val(fn_);
            let level = self.checker.mutex_level_of(sp.start);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("mutexnew")),
                    ("dst", jint(dst)),
                    ("val", jint(v)),
                    ("level", jint(level)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        // Some(x) is the identity on values (Opt = raw value | None)
        if callee.kind == "var" && expr_name(callee) == "Some" {
            if let Some(ExprItem::Expr(x)) = expr.items.first() {
                return self.lower_expr(fn_, cur, x, env, sym, propagate);
            }
            return self.const_(fn_, cur, Json::Null, Some(sp));
        }
        let (kind, name) = self.resolve_callee(expr, env);
        let name = name.unwrap_or_default();
        if kind == "struct" {
            let fields: Vec<String> = self
                .prog
                .struct_field_ty(&name)
                .map(|v| v.iter().map(|(n, _)| n.clone()).collect())
                .unwrap_or_default();
            let dst = self.alloc(fn_, cur, 32 + 16 * fields.len() as i64, "arc", Some(sp));
            let mut fvals: Vec<Json> = Vec::new();
            for (i, a) in expr.items.iter().enumerate() {
                if let ExprItem::Expr(x) = a {
                    let v = self.lower_expr(fn_, cur, x, env, sym, false);
                    let fname = if i < fields.len() {
                        fields[i].clone()
                    } else {
                        format!("f{}", i)
                    };
                    fvals.push(Json::Array(vec![jstr(&fname), jint(v)]));
                }
            }
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("structlit")),
                    ("dst", jint(dst)),
                    ("type", jstr(&name)),
                    ("fields", Json::Array(fvals)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if kind == "method" && name == "poll" {
            let obj = self.lower_expr(fn_, cur, callee.a.as_ref().expect("poll obj"), env, sym, false);
            let mut cur2 = cur;
            if let Some(c) = self.cur {
                cur2 = c;
            }
            let dst = self.fresh_val(fn_);
            let rdy = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur2,
                inst(vec![
                    ("op", jstr("taskpoll")),
                    ("dst", jint(dst)),
                    ("ready", jint(rdy)),
                    ("obj", jint(obj)),
                    ("span", span_json(sp)),
                ]),
            );
            let slot_r = self.fresh_slot(fn_, "__pollres", "arc");
            let join_bb = self.new_block(fn_);
            let pend_bb = self.new_block(fn_);
            self.store_slot(fn_, cur2, &slot_r, dst, Some(sp));
            let nv = self.const_(fn_, pend_bb, Json::Null, Some(sp));
            self.store_slot(fn_, pend_bb, &slot_r, nv, Some(sp));
            self.set_term(
                fn_,
                pend_bb,
                jobj(vec![("kind", jstr("jump")), ("to", jint(join_bb))]),
            );
            self.set_term(
                fn_,
                cur2,
                jobj(vec![
                    ("kind", jstr("branch")),
                    ("cond", jint(rdy)),
                    ("then", jint(join_bb)),
                    ("else", jint(pend_bb)),
                ]),
            );
            self.cur = Some(join_bb);
            return self.load_slot(fn_, join_bb, &slot_r, Some(sp));
        }
        if kind == "method" && (name == "lock" || name == "unlock") {
            let obj = self.lower_expr(fn_, cur, callee.a.as_ref().expect("lock obj"), env, sym, false);
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr(&name)),
                    ("dst", jint(dst)),
                    ("obj", jint(obj)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if kind == "method" && name == "with_lock" {
            let mut cur = cur;
            let obj = self.lower_expr(fn_, cur, callee.a.as_ref().expect("with_lock obj"), env, sym, false);
            if let Some(c) = self.cur {
                cur = c;
            }
            let lockdst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("lock")),
                    ("dst", jint(lockdst)),
                    ("obj", jint(obj)),
                    ("span", span_json(sp)),
                ]),
            );
            let vreg = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("fieldget")),
                    ("dst", jint(vreg)),
                    ("obj", jint(obj)),
                    ("field", jstr("value")),
                    ("span", span_json(sp)),
                ]),
            );
            let fexpr = expr
                .items
                .iter()
                .find_map(|it| {
                    if let ExprItem::Expr(x) = it {
                        Some(x)
                    } else {
                        None
                    }
                })
                .expect("with_lock closure arg");
            let fv = self.lower_expr(fn_, cur, fexpr, env, sym, false);
            if let Some(c) = self.cur {
                cur = c;
            }
            let res = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("callval")),
                    ("dst", jint(res)),
                    ("fn", jint(fv)),
                    ("args", Json::Array(vec![jint(vreg)])),
                    ("propagate", Json::Bool(false)),
                    ("span", span_json(sp)),
                ]),
            );
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("fieldset")),
                    ("obj", jint(obj)),
                    ("field", jstr("value")),
                    ("val", jint(res)),
                    ("span", span_json(sp)),
                ]),
            );
            let unlockdst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("unlock")),
                    ("dst", jint(unlockdst)),
                    ("obj", jint(obj)),
                    ("span", span_json(sp)),
                ]),
            );
            return res;
        }
        if kind == "method" && self.checker.fn_field_calls.contains(&sp.start) {
            let fv = self.lower_expr(fn_, cur, callee, env, sym, false);
            let mut cur2 = cur;
            if let Some(c) = self.cur {
                cur2 = c;
            }
            let mut args: Vec<Json> = Vec::new();
            for a in &expr.items {
                if let ExprItem::Expr(x) = a {
                    args.push(jint(self.lower_expr(fn_, cur2, x, env, sym, false)));
                }
            }
            if let Some(c) = self.cur {
                cur2 = c;
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur2,
                inst(vec![
                    ("op", jstr("callval")),
                    ("dst", jint(dst)),
                    ("fn", jint(fv)),
                    ("args", Json::Array(args)),
                    ("propagate", Json::Bool(propagate)),
                    ("presult", Json::Bool(self.presult)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if kind == "method" {
            let obj = self.lower_expr(fn_, cur, callee.a.as_ref().expect("method obj"), env, sym, false);
            let mut args: Vec<Json> = Vec::new();
            for a in &expr.items {
                if let ExprItem::Expr(x) = a {
                    args.push(jint(self.lower_expr(fn_, cur, x, env, sym, false)));
                }
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("method")),
                    ("dst", jint(dst)),
                    ("obj", jint(obj)),
                    ("method", jstr(&name)),
                    ("args", Json::Array(args)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if kind == "value" {
            let slot = env_get(env, &name).unwrap_or_default();
            let fv = self.load_slot(fn_, cur, &slot, Some(sp));
            let mut args: Vec<Json> = Vec::new();
            for a in &expr.items {
                if let ExprItem::Expr(x) = a {
                    args.push(jint(self.lower_expr(fn_, cur, x, env, sym, false)));
                }
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("callval")),
                    ("dst", jint(dst)),
                    ("fn", jint(fv)),
                    ("args", Json::Array(args)),
                    ("propagate", Json::Bool(propagate)),
                    ("presult", Json::Bool(self.presult)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        if kind == "value_expr" {
            let fv = self.lower_expr(fn_, cur, callee, env, sym, false);
            let mut args: Vec<Json> = Vec::new();
            for a in &expr.items {
                if let ExprItem::Expr(x) = a {
                    args.push(jint(self.lower_expr(fn_, cur, x, env, sym, false)));
                }
            }
            let dst = self.fresh_val(fn_);
            self.emit(
                fn_,
                cur,
                inst(vec![
                    ("op", jstr("callval")),
                    ("dst", jint(dst)),
                    ("fn", jint(fv)),
                    ("args", Json::Array(args)),
                    ("propagate", Json::Bool(propagate)),
                    ("presult", Json::Bool(self.presult)),
                    ("span", span_json(sp)),
                ]),
            );
            return dst;
        }
        // fn / builtin
        let mut args: Vec<Json> = Vec::new();
        for a in &expr.items {
            if let ExprItem::Expr(x) = a {
                args.push(jint(self.lower_expr(fn_, cur, x, env, sym, false)));
            }
        }
        let dst = self.fresh_val(fn_);
        self.emit(
            fn_,
            cur,
            inst(vec![
                ("op", jstr("call")),
                ("dst", jint(dst)),
                ("callee", jstr(&name)),
                ("args", Json::Array(args)),
                ("typeargs", jstrs(&expr.args)),
                ("propagate", Json::Bool(propagate)),
                ("presult", Json::Bool(self.presult)),
                ("span", span_json(sp)),
            ]),
        );
        dst
    }
}

fn _dotted(expr: &Expr) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Option<&Expr> = Some(expr);
    while let Some(e) = cur {
        if e.kind == "field" {
            parts.push(expr_name(e));
            cur = e.a.as_deref();
        } else {
            break;
        }
    }
    match cur {
        Some(e) if e.kind == "var" => {
            parts.push(expr_name(e));
            parts.reverse();
            Some(parts.join("."))
        }
        _ => None,
    }
}

/// Visit children in Python `_expr_children` order:
/// a, b, items (pair: k then v; case: payload expr), body.
/// Closure returns false to stop early.
fn each_child(e: &Expr, f: &mut dyn FnMut(&Expr) -> bool) -> bool {
    if let Some(a) = &e.a {
        if !f(a) {
            return false;
        }
    }
    if let Some(b) = &e.b {
        if !f(b) {
            return false;
        }
    }
    for it in &e.items {
        match it {
            ExprItem::Expr(x) => {
                if !f(x) {
                    return false;
                }
            }
            ExprItem::Pair(k, v) => {
                if !f(k) {
                    return false;
                }
                if !f(v) {
                    return false;
                }
            }
            ExprItem::Case(mc) => {
                if let CasePayload::Expr(p) = &mc.payload {
                    if !f(p) {
                        return false;
                    }
                }
            }
        }
    }
    if let Some(bd) = &e.body {
        if !f(bd) {
            return false;
        }
    }
    true
}
