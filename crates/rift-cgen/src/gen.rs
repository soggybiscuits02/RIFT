//! `CGen.generate` and friends: struct tables, forward decls,
//! task helpers, per-function wrappers and the Val* `_impl`
//! emission (port of cgen.py CGen core methods).

use std::collections::{HashMap, HashSet};

use rift_core::json::Json;
use rift_rir::RirFn;

use crate::ffi::{ffi_ctype, ffi_marshal_return, ffi_unmarshal, ty_spec};
use crate::runtime::{PLAIN_GLOBALS, RUNTIME_C, RUNTIME_THREAD_C, THREAD_GLOBALS};
use crate::scalar::{json_int, scalar_ctype};
use crate::{c_str, ig, ii_opt, sanitize, sy, term_get, term_kind, CodegenError, CGen};

impl<'a> CGen<'a> {
    pub fn struct_tables(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        let mut descs: Vec<(String, String, usize)> = Vec::new();
        let mut names: Vec<String> =
            self.prog.struct_fields.iter().map(|(n, _)| n.clone()).collect();
        // v0.5: battery struct descriptors only when the battery
        // is used, so battery-free programs emit identical C.
        let want: &[&str] = match (self.uses_proc, self.uses_regex) {
            (true, true) => &["ProcOut", "Match"],
            (true, false) => &["ProcOut"],
            (false, true) => &["Match"],
            (false, false) => &[],
        };
        for w in want {
            if !names.iter().any(|n| n == w)
                && self
                    .prog
                    .builtin_structs
                    .iter()
                    .any(|(n, _)| n == w)
            {
                names.push(w.to_string());
            }
        }
        names.sort();
        for name in &names {
            let fields = self
                .prog
                .struct_fields
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, f)| f)
                .or_else(|| {
                    self.prog
                        .builtin_structs
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, f)| f)
                })
                .unwrap();
            let fname = format!("desc_{}", sanitize(name));
            lines.push(format!("static const FieldDesc {}[] = {{", fname));
            for (fname2, fty) in fields {
                lines.push(format!(
                    "    {{{}, {}}},",
                    c_str(fname2),
                    c_str(&ty_spec(fty))
                ));
            }
            lines.push("};".to_string());
            descs.push((name.clone(), fname, fields.len()));
        }
        lines.push("const StructDesc rift_structs[] = {".to_string());
        for (name, fname, n) in &descs {
            lines.push(format!("    {{{}, {}, {}}},", c_str(name), fname, n));
        }
        lines.push("};".to_string());
        lines.push(format!("const long rift_struct_count = {};", descs.len()));
        lines.join("\n")
    }

    /// Baked `!Proc` grant emitted ahead of the proc C section:
    /// mode 0 = deny (E903), 1 = allow any, 2 = allowlist.
    fn proc_prelude(&self) -> String {
        let (mode, list): (i32, Vec<String>) = match &self.proc_allow {
            None => (0, Vec::new()),
            Some(l) if l.is_empty() => (1, Vec::new()),
            Some(l) => (2, l.clone()),
        };
        let items: Vec<String> = list.iter().map(|b| format!("{},", c_str(b))).collect();
        format!(
            "\nstatic const int rift_proc_mode = {};\nstatic const char *const rift_proc_allow[] = {{{}NULL}};\nstatic const char *const rift_proc_allow_str = {};\n",
            mode,
            items.concat(),
            c_str(&list.join(","))
        )
    }

    pub fn generate(&mut self, entry_qname: &str) -> Result<String, CodegenError> {
        if self.fn_get(entry_qname).is_none() {
            return Err(CodegenError(format!(
                "E300: entry function '{}' not in RIR",
                entry_qname
            )));
        }
        let runtime: String = if self.threaded {
            RUNTIME_THREAD_C.replace("__RUNTIME_BASE__", RUNTIME_C)
        } else {
            RUNTIME_C.replace(THREAD_GLOBALS, PLAIN_GLOBALS)
        };
        let mut out: Vec<String> = vec![runtime];
        // Scalar analysis first: it also decides the unboxed-list
        // runtime gate below.
        self.compute_scalar();
        // v0.5 battery C sections (feature-gated; absent for
        // battery-free programs, keeping v0.4 C byte-identical).
        if self.uses_proc {
            out.push(self.proc_prelude());
            out.push(crate::runtime::RUNTIME_PROC_C.to_string());
        }
        if self.uses_regex {
            out.push(crate::runtime::RUNTIME_REGEX_C.to_string());
        }
        if self.uses_db {
            out.push(crate::runtime::RUNTIME_DB_C.to_string());
        }
        if self.uses_ul {
            out.push(crate::runtime::RUNTIME_UL_C.to_string());
        }
        out.push(self.structs_c.clone());
        let caps_map: HashMap<String, Vec<String>> = {
            let mut caps: HashMap<String, Vec<String>> = HashMap::new();
            for (_q, fn_) in self.fns.iter() {
                for (_bid, blk) in &fn_.blocks {
                    for inst in &blk.insts {
                        if matches!(ig(inst, "op"), Some(Json::Str(s)) if s == "closure") {
                            if let Some(Json::Str(fname)) = ig(inst, "fn") {
                                let keys: Vec<String> = match ig(inst, "captures") {
                                    Some(Json::Object(p)) => {
                                        p.iter().map(|(k, _)| k.clone()).collect()
                                    }
                                    _ => Vec::new(),
                                };
                                caps.insert(fname.clone(), keys);
                            }
                        }
                    }
                }
            }
            caps
        };
        self.lambda_caps = caps_map;
        let mut lam_names: Vec<String> = self.lambda_caps.keys().cloned().collect();
        lam_names.sort();
        self.lambda_ids = lam_names
            .iter()
            .enumerate()
            .map(|(i, q)| (q.clone(), i as i64))
            .collect();
        // forward declarations
        let mut sorted_names: Vec<String> = self.fns.iter().map(|(k, _)| k.clone()).collect();
        sorted_names.sort();
        for qname in &sorted_names {
            let fn_ = self.fn_get(qname).unwrap();
            let mut plist: Vec<String> = Vec::new();
            if self.lambda_caps.contains_key(qname) && !self.prog.fns.contains_key(qname) {
                plist.push("Val *__cl".to_string());
            }
            plist.extend((0..fn_.params.len()).map(|i| format!("Val *a{}", i)));
            let params = plist.join(", ");
            out.push(format!("static Val *{}_impl({});", sy(qname), params));
            out.push(format!("static Val *{}({});", sy(qname), params));
            if let Some(meta) = self.scalar.get(qname) {
                let cps = if meta.params.is_empty() {
                    "void".to_string()
                } else {
                    meta.params
                        .iter()
                        .map(|k| scalar_ctype(k).to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                out.push(format!(
                    "static {} {}_s({});",
                    scalar_ctype(meta.ret),
                    sy(qname),
                    cps
                ));
            }
        }
        if !self.lambda_ids.is_empty() {
            out.push("static Val *closure_call(Val *, Val **, long, const char *);".to_string());
        }
        let pollers: Vec<String> = {
            let mut v: Vec<String> = self
                .fns
                .iter()
                .map(|(k, _)| k.clone())
                .filter(|q| q.ends_with("__poll"))
                .collect();
            v.sort();
            v
        };
        if !pollers.is_empty() {
            out.push(self.task_helpers(&pollers).join("\n"));
        }
        for qname in &sorted_names {
            let fn_ = self.fn_get(qname).unwrap().clone();
            out.push(self.wrapper(qname, &fn_));
            if let Some(meta) = self.scalar.get(qname) {
                // cloned scalar_impl borrow: compute first
                let src = self.scalar_impl(qname, &fn_, meta);
                out.push(src);
            }
            out.push(self.impl_(qname, &fn_));
        }
        if !self.lambda_ids.is_empty() {
            out.push(self.closure_dispatch());
        }
        out.push("int main(void) {".to_string());
        out.push("    init_limits();".to_string());
        let nargs = self.fn_get(entry_qname).unwrap().params.len();
        let args: Vec<&str> = (0..nargs).map(|_| "mk_none()").collect();
        out.push(format!("    Val *r = {}({});", sy(entry_qname), args.join(", ")));
        out.push("    if (r && r->tag == T_ERR) die_trap();".to_string());
        out.push("    fflush(stdout);".to_string());
        out.push("    return 0;".to_string());
        out.push("}".to_string());
        let src = out.join("\n");
        if !self.errors.is_empty() {
            let mut errs: Vec<&String> = self.errors.iter().collect();
            errs.sort();
            errs.dedup();
            let joined: Vec<&str> = errs.iter().map(|s| s.as_str()).collect();
            return Err(CodegenError(format!(
                "E300: native backend does not support: {}",
                joined.join("; ")
            )));
        }
        Ok(src)
    }

    fn task_helpers(&self, pollers: &[String]) -> Vec<String> {
        let mut lines: Vec<String> = vec![
            "static Val *task_field_or_none(Val *o, const char *f) {".to_string(),
            "    if (o && o->tag == T_STRUCT)".to_string(),
            "        for (long k = 0; k < o->len; k++)".to_string(),
            "            if (!strcmp(o->fnames[k], f)) return o->elems[k];".to_string(),
            "    return mk_none();".to_string(),
            "}".to_string(),
            "static Val *task_slot_get(Val *t, const char *f) {".to_string(),
            "    return task_field_or_none(task_field_or_none(t, \"slots\"), f);".to_string(),
            "}".to_string(),
            "static void task_slot_set(Val *t, const char *f, Val *v, const char *sym) {".to_string(),
            "    Val *s = task_field_or_none(t, \"slots\");".to_string(),
            "    if (s && s->tag == T_STRUCT) field_set(s, f, v, sym);".to_string(),
            "}".to_string(),
            "static Val *task_poll_dispatch(Val *t, const char *sym) {".to_string(),
            "    Val *p = task_field_or_none(t, \"poller\");".to_string(),
            "    const char *n = (p && p->tag == T_STR) ? p->s : \"\";".to_string(),
        ];
        for q in pollers {
            lines.push(format!(
                "    if (!strcmp(n, {})) return {}(t);",
                c_str(q),
                sy(q)
            ));
        }
        lines.extend([
            "    trap_now(\"E300\", \"unknown task poller\", sym);".to_string(),
            "    return mk_none();".to_string(),
            "}".to_string(),
            "static int task_poll_once(Val *t, const char *sym) {".to_string(),
            "    Val *d = task_field_or_none(t, \"done\");".to_string(),
            "    if (d && d->i) return 1;".to_string(),
            "    Val *r = task_field_or_none(t, \"running\");".to_string(),
            "    if (r && r->i) return 0;".to_string(),
            "    Val *s = task_field_or_none(t, \"slots\");".to_string(),
            "    Val *snv = task_field_or_none(t, \"state_slot\");".to_string(),
            "    const char *sn = (snv && snv->tag == T_STR) ? snv->s : \"__tstate\";".to_string(),
            "    if (s && s->tag == T_STRUCT) field_set(s, sn, task_field_or_none(t, \"state\"), sym);".to_string(),
            "    field_set(t, \"running\", mk_int(1), sym);".to_string(),
            "    (void)task_poll_dispatch(t, sym);".to_string(),
            "    field_set(t, \"running\", mk_int(0), sym);".to_string(),
            "    if (s && s->tag == T_STRUCT) field_set(t, \"state\", task_field_or_none(s, sn), sym);".to_string(),
            "    d = task_field_or_none(t, \"done\");".to_string(),
            "    return (d && d->i) ? 1 : 0;".to_string(),
            "}".to_string(),
            "static Val *task_await(Val *t, const char *sym) {".to_string(),
            "    for (;;) {".to_string(),
            "        if (task_poll_once(t, sym)) break;".to_string(),
            "        Val *w = t;".to_string(),
            "        for (long _k = 0; _k < 4096; _k++) {".to_string(),
            "            Val *wd = task_field_or_none(w, \"done\");".to_string(),
            "            Val *nxt = (wd && wd->i) ? NULL : task_field_or_none(w, \"waiting\");".to_string(),
            "            Val *nd = nxt ? task_field_or_none(nxt, \"done\") : NULL;".to_string(),
            "            if (!nxt || nxt->tag != T_STRUCT || nxt == w || (nd && nd->i)) break;".to_string(),
            "            w = nxt;".to_string(),
            "        }".to_string(),
            "        if (w && w->tag == T_STRUCT && w != t) (void)task_poll_once(w, sym);".to_string(),
            "    }".to_string(),
            "    return task_field_or_none(t, \"result\");".to_string(),
            "}".to_string(),
        ]);
        lines
    }

    pub fn meter_off(&self, qname: &str) -> bool {
        self.release || self.total_fns.contains(qname)
    }

    fn closure_dispatch(&self) -> String {
        let mut lines: Vec<String> = vec![
            "static Val *closure_call(Val *__cl, Val **__args, long __n, const char *__sym) {".to_string(),
            "    if (!__cl || __cl->tag != T_CLOSURE) { char fb[61]; fmt_val(__cl, fb, sizeof(fb)); char m[160]; snprintf(m, sizeof(m), \"value is not callable: %s\", fb); trap_now(\"E162\", m, __sym); }".to_string(),
            "    switch (__cl->i) {".to_string(),
        ];
        let mut entries: Vec<(&String, &i64)> = self.lambda_ids.iter().collect();
        entries.sort_by_key(|(_, id)| **id);
        for (qname, lid) in entries {
            let fn_ = self.fn_get(qname).unwrap();
            let mut cargs: Vec<String> = Vec::new();
            if !self.prog.fns.contains_key(qname) {
                cargs.push("__cl".to_string());
            }
            cargs.extend((0..fn_.params.len()).map(|i| format!("__args[{}]", i)));
            lines.push(format!(
                "        case {}: return {}({});",
                lid,
                sy(qname),
                cargs.join(", ")
            ));
        }
        lines.push("        default: { char m[160]; snprintf(m, sizeof(m), \"missing closure fn %s\", __cl->s ? __cl->s : \"\"); trap_now(\"E162\", m, __sym); }".to_string());
        lines.push("    }".to_string());
        lines.push("    return mk_none();".to_string());
        lines.push("}".to_string());
        lines.join("\n")
    }

    fn wrapper(&self, qname: &str, fn_: &RirFn) -> String {
        let is_lambda =
            self.lambda_caps.contains_key(qname) && !self.prog.fns.contains_key(qname);
        let mut params: Vec<String> = Vec::new();
        if is_lambda {
            params.push("Val *__cl".to_string());
        }
        params.extend((0..fn_.params.len()).map(|i| format!("Val *a{}", i)));
        let mut arglist: Vec<String> = Vec::new();
        if is_lambda {
            arglist.push("__cl".to_string());
        }
        arglist.extend((0..fn_.params.len()).map(|i| format!("a{}", i)));
        if self.release {
            return [
                format!("static Val *{}({}) {{", sy(qname), params.join(", ")),
                format!("    return {}_impl({});", sy(qname), arglist.join(", ")),
                "}".to_string(),
            ]
            .join("\n");
        }
        [
            format!("static Val *{}({}) {{", sy(qname), params.join(", ")),
            format!(
                "    if (++call_depth > 1000) trap_now(\"E163\", \"call depth exceeded (possible unbounded recursion)\", {});",
                c_str(qname)
            ),
            format!(
                "    Val *r = {}_impl({});",
                sy(qname),
                arglist.join(", ")
            ),
            "    call_depth--;".to_string(),
            "    return r;".to_string(),
            "}".to_string(),
        ]
        .join("\n")
    }

    fn ffi_impl(&self, qname: &str, fn_: &RirFn) -> String {
        let sig = self.prog.fns.get(qname).expect("extern fn signature");
        let csym = fn_.extern_sym.clone().unwrap_or_default();
        let sym = c_str(qname);
        let params: Vec<String> = (0..fn_.params.len())
            .map(|i| format!("Val *a{}", i))
            .collect();
        let mut lines: Vec<String> =
            vec![format!("static Val *{}_impl({}) {{", sy(qname), params.join(", "))];
        let mut ctypes: Vec<String> = Vec::new();
        for (i, p) in sig.params.iter().enumerate() {
            let ct = ffi_ctype(&p.1);
            ctypes.push(ct);
            lines.extend(ffi_unmarshal(i, &p.1, &sym));
        }
        let ret_ty = &sig.ret;
        let cret = ffi_ctype(ret_ty);
        lines.push(format!(
            "    extern {} {}({});",
            cret,
            csym,
            if ctypes.is_empty() { "void".to_string() } else { ctypes.join(", ") }
        ));
        let call_args: Vec<String> = (0..sig.params.len()).map(|i| format!("c{}", i)).collect();
        if cret == "void" {
            lines.push(format!("    {}({});", csym, call_args.join(", ")));
            lines.push("    return mk_none();".to_string());
        } else {
            lines.push(format!("    {} __r = {}({});", cret, csym, call_args.join(", ")));
            lines.push(format!("    {}", ffi_marshal_return(ret_ty, &sym)));
        }
        lines.push("}".to_string());
        lines.join("\n")
    }

    pub fn impl_(&mut self, qname: &str, fn_: &RirFn) -> String {
        if fn_.extern_sym.is_some() {
            return self.ffi_impl(qname, fn_);
        }
        if let Some(meta) = self.scalar.get(qname) {
            return self.scalar_adapter(qname, fn_, meta);
        }
        let sizes: HashMap<i64, i64> = fn_
            .val_sizes
            .iter()
            .filter_map(|(k, v)| k.parse::<i64>().ok().map(|kk| (kk, *v)))
            .collect();
        let mut regs: HashSet<i64> = HashSet::new();
        let mut slots: HashSet<String> = fn_.slots.iter().cloned().collect();
        if let Some(caps) = self.lambda_caps.get(qname).cloned() {
            let ps: HashSet<String> = fn_.param_slots.iter().cloned().collect();
            for c in &caps {
                if !ps.contains(c) {
                    slots.insert(c.clone());
                }
            }
        }
        for (_bid, blk) in &fn_.blocks {
            for inst in &blk.insts {
                if let Some(d) = ii_opt(inst, "dst") {
                    regs.insert(d);
                }
            }
            if let Some(v) = term_get(&blk.term, "val").and_then(json_int) {
                regs.insert(v);
            }
            if let Some(c) = term_get(&blk.term, "cond").and_then(json_int) {
                regs.insert(c);
            }
            let _ = &slots;
        }
        let mut lines: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        if self.lambda_caps.contains_key(qname) && !self.prog.fns.contains_key(qname) {
            params.push("Val *__cl".to_string());
        }
        params.extend((0..fn_.params.len()).map(|i| format!("Val *a{}", i)));
        lines.push(format!(
            "static Val *{}_impl({}) {{",
            sy(qname),
            params.join(", ")
        ));
        let mut slot_sorted: Vec<&String> = slots.iter().collect();
        slot_sorted.sort();
        for slot in &slot_sorted {
            lines.push(format!("    Val *slot_{} = NULL;", sanitize(slot)));
        }
        let mut reg_sorted: Vec<i64> = regs.iter().cloned().collect();
        reg_sorted.sort();
        for r in &reg_sorted {
            lines.push(format!("    Val *v{} = NULL;", r));
        }
        for (i, slot) in fn_.param_slots.iter().enumerate() {
            lines.push(format!("    slot_{} = a{};", sanitize(slot), i));
        }
        if let Some(caps) = self.lambda_caps.get(qname).cloned() {
            let ps: HashSet<String> = fn_.param_slots.iter().cloned().collect();
            for c in &caps {
                if !ps.contains(c) {
                    lines.push(format!(
                        "    slot_{} = closure_get_str(__cl, {});",
                        sanitize(c),
                        c_str(c)
                    ));
                }
            }
        }
        self.consts = HashMap::new();
        for (_bid, blk) in &fn_.blocks {
            for inst in &blk.insts {
                if matches!(ig(inst, "op"), Some(Json::Str(s)) if s == "const") {
                    if let Some(d) = ii_opt(inst, "dst") {
                        let v = ig(inst, "val").cloned().unwrap_or(Json::Null);
                        self.consts.insert(d, v);
                    }
                }
            }
        }
        let mut skip: HashMap<i64, i64> = HashMap::new();
        let mut spawn_info: HashMap<(i64, usize), Vec<crate::par::BranchMeta>> = HashMap::new();
        let mut pre: Vec<String> = Vec::new();
        if self.threaded {
            let (p, s, si) = self.extract_pars(qname, fn_, &sizes);
            pre = p;
            skip = s;
            spawn_info = si;
        }
        let mut bids: Vec<i64> = fn_.blocks.iter().map(|(b, _)| *b).collect();
        bids.sort();
        for bid in bids {
            if skip.contains_key(&bid) {
                continue;
            }
            let blk = fn_.block(bid).unwrap();
            lines.push(format!("  L{}:;", bid));
            for (idx, inst) in blk.insts.iter().enumerate() {
                if let Some(branches) = spawn_info.get(&(bid, idx)) {
                    lines.extend(self.par_spawn_code(qname, branches));
                } else {
                    lines.extend(self.inst(qname, inst, &sizes));
                }
            }
            match term_kind(&blk.term) {
                "ret" => {
                    match term_get(&blk.term, "val").and_then(json_int) {
                        Some(v) => lines.push(format!("    return v{};", v)),
                        None => lines.push("    return mk_none();".to_string()),
                    }
                }
                "jump" => {
                    let to = term_get(&blk.term, "to").and_then(json_int).unwrap_or(0);
                    let target = skip.get(&to).cloned().unwrap_or(to);
                    lines.push(format!("    goto L{};", target));
                }
                "branch" => {
                    let cond = term_get(&blk.term, "cond").and_then(json_int).unwrap_or(0);
                    let then = term_get(&blk.term, "then").and_then(json_int).unwrap_or(0);
                    let els = term_get(&blk.term, "else").and_then(json_int).unwrap_or(0);
                    let t2 = skip.get(&then).cloned().unwrap_or(then);
                    let e2 = skip.get(&els).cloned().unwrap_or(els);
                    lines.push(format!(
                        "    if (truthy(v{})) goto L{}; else goto L{};",
                        cond, t2, e2
                    ));
                }
                _ => {}
            }
        }
        // Python: return "\n".join(pre + lines) — pre comes FIRST.
        let mut all = pre;
        all.extend(lines);
        all.push("    return mk_none();".to_string());
        all.push("}".to_string());
        all.join("\n")
    }

    pub fn err_check(&self, var: &str, propagate: bool, presult: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        if presult {
            parts.push(format!(
                "if ({} && {}->tag == T_ERR && trap_fallible) {{ {} = mk_err_result(trap_code, trap_msg); clear_trap(); }}",
                var, var, var
            ));
        }
        if propagate {
            parts.push(format!(
                "if ({} && {}->tag == T_ERR) {{ clear_trap(); return mk_none(); }}",
                var, var
            ));
        } else if !presult {
            parts.push(format!("if ({} && {}->tag == T_ERR) return {};", var, var, var));
        }
        parts.join(" ")
    }
}
