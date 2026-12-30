//! `_inst`, `_call`, `_method` — the Val* instruction emitter
//! (port of cgen.py CGen._inst and helpers).

use std::collections::HashMap;

use rift_core::json::{py_float_repr, Json};

use crate::{c_str, c_str_json, ig, ii, ii_opt, sanitize, sy, CGen};

fn ds(inst: &Json) -> String {
    // Python f"v{dst}" with dst possibly None -> "vNone".
    match ii_opt(inst, "dst") {
        Some(d) => d.to_string(),
        None => "None".to_string(),
    }
}

fn reg_list(inst: &Json, key: &str) -> Vec<String> {
    crate::iarr(inst, key)
        .iter()
        .map(|v| format!("v{}", v.as_int().map(|i| i as i64).unwrap_or(0)))
        .collect()
}

impl<'a> CGen<'a> {
    pub fn inst(&mut self, qname: &str, inst: &Json, sizes: &HashMap<i64, i64>) -> Vec<String> {
        let op = match ig(inst, "op") {
            Some(Json::Str(s)) => s.clone(),
            _ => String::new(),
        };
        let sym = c_str(qname);
        let dst = ds(inst);
        let mut l: Vec<String> = Vec::new();
        match op.as_str() {
            "fueltick" => {
                if !self.release {
                    let cost = ii_opt(inst, "cost").unwrap_or(1);
                    l.push(format!("    charge_fuel({}, {});", cost, sym));
                }
            }
            "const" => {
                let v = ig(inst, "val").cloned().unwrap_or(Json::Null);
                match &v {
                    Json::Array(a)
                        if a.len() == 2 && matches!(&a[0], Json::Str(s) if s == "__enum__") =>
                    {
                        let name = match &a[1] {
                            Json::Str(s) => s.clone(),
                            other => other.dumps(false),
                        };
                        l.push(format!("    v{} = mk_enum({});", dst, c_str(&name)));
                    }
                    Json::Null => l.push(format!("    v{} = mk_none();", dst)),
                    Json::Bool(true) => l.push(format!("    v{} = mk_bool(1);", dst)),
                    Json::Bool(false) => l.push(format!("    v{} = mk_bool(0);", dst)),
                    Json::Int(i) => {
                        if *i < -(1i128 << 63) || *i > (1i128 << 63) - 1 {
                            l.push(format!(
                                "    trap_now(\"E152\", \"integer overflow\", {});",
                                sym
                            ));
                            l.push(format!("    v{} = mk_none();", dst));
                        } else {
                            l.push(format!("    v{} = mk_int({}LL);", dst, i));
                        }
                    }
                    Json::Float(f) => {
                        l.push(format!("    v{} = mk_float({});", dst, py_float_repr(*f)))
                    }
                    Json::Str(s) => l.push(format!("    v{} = mk_str({});", dst, c_str(s))),
                    _ => l.push(format!("    v{} = mk_none();", dst)),
                }
            }
            "load" => {
                let slot = match ig(inst, "slot") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!("    v{} = slot_{};", dst, sanitize(slot)));
            }
            "store" => {
                let slot = match ig(inst, "slot") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!("    slot_{} = v{};", sanitize(slot), ii(inst, "src")));
            }
            "alloc" | "reusealloc" => {
                let sz = ii_opt(inst, "size").unwrap_or(32);
                l.push(format!("    charge_mem({}, {});", sz, sym));
                l.push(format!("    v{} = mk_none();", dst));
            }
            "dup" => {}
            "drop" => {
                let sz = ii_opt(inst, "val").and_then(|v| sizes.get(&v)).cloned().unwrap_or(0);
                if sz != 0 {
                    l.push(format!("    free_mem({});", sz));
                }
            }
            "listlit" => {
                let elems = reg_list(inst, "elems");
                let arr = format!("{{{}}}", elems.join(", "));
                l.push(format!(
                    "    {{ Val *__items[] = {}; v{} = mk_list(__items, {}); }}",
                    arr,
                    dst,
                    elems.len()
                ));
            }
            "dictlit" => {
                let pairs = crate::iarr(inst, "pairs");
                let mut sets = String::new();
                for p in pairs.iter() {
                    let pair = p.as_array().expect("dictlit pair");
                    let kk = pair[0].as_int().unwrap_or(0) as i64;
                    let vv = pair[1].as_int().unwrap_or(0) as i64;
                    sets.push_str(&format!(" dict_set(v{}, v{}, v{});", dst, kk, vv));
                }
                l.push(format!("    {{ v{} = mk_dict();{} }}", dst, sets));
            }
            "structlit" => {
                let fields = crate::iarr(inst, "fields");
                let mut vals: Vec<String> = Vec::new();
                let mut names: Vec<String> = Vec::new();
                for f in fields {
                    let pair = f.as_array().expect("structlit field");
                    let name = match &pair[0] {
                        Json::Str(s) => s.clone(),
                        _ => String::new(),
                    };
                    let v = pair[1].as_int().unwrap_or(0) as i64;
                    vals.push(format!("v{}", v));
                    names.push(format!("(char*){}", c_str(&name)));
                }
                let ty = match ig(inst, "type") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!(
                    "    {{ Val *__fvals[] = {{{}}}; char *__fnames[] = {{{}}}; v{} = mk_struct({}, __fnames, __fvals, {}); }}",
                    vals.join(", "),
                    names.join(", "),
                    dst,
                    c_str(ty),
                    fields.len()
                ));
            }
            "indexget" => {
                let elided = matches!(ig(inst, "elided"), Some(Json::Bool(true)));
                l.push(format!(
                    "    v{} = index_get(v{}, v{}, {}, {});",
                    dst,
                    ii(inst, "arr"),
                    ii(inst, "idx"),
                    sym,
                    if elided { 1 } else { 0 }
                ));
            }
            "indexset" => {
                l.push(format!(
                    "    {{ Val *__a = v{}; Val *__i = v{}; if (__a && __a->tag == T_DICT) dict_set(__a, __i, v{}); else if (!__a || __a->tag != T_LIST || !__i || __i->tag != T_INT || __i->i < 0 || __i->i >= __a->len) trap_now(\"E150\", \"index out of bounds\", {}); else __a->elems[__i->i] = v{}; }}",
                    ii(inst, "arr"),
                    ii(inst, "idx"),
                    ii(inst, "val"),
                    sym,
                    ii(inst, "val")
                ));
            }
            "fieldget" => {
                let field = match ig(inst, "field") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!(
                    "    v{} = field_get(v{}, {}, {});",
                    dst,
                    ii(inst, "obj"),
                    c_str(field),
                    sym
                ));
            }
            "fieldset" => {
                let field = match ig(inst, "field") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!(
                    "    field_set(v{}, {}, v{}, {});",
                    ii(inst, "obj"),
                    c_str(field),
                    ii(inst, "val"),
                    sym
                ));
            }
            "len" => {
                l.push(format!(
                    "    v{} = mk_int((int64_t)len_of(v{}, {}));",
                    dst,
                    ii(inst, "obj"),
                    sym
                ));
            }
            "binop" => {
                let b = match ig(inst, "bin") {
                    Some(Json::Str(s)) => s.clone(),
                    None => "None".to_string(),
                    Some(_) => "None".to_string(),
                };
                let a_s = format!("v{}", ii(inst, "a"));
                let bb_s = format!("v{}", ii(inst, "b"));
                match b.as_str() {
                    "+" | "-" | "*" | "/" | "%" | "&" | "^" => {
                        if self.proven.contains(qname) {
                            let mut guard = String::new();
                            if b == "/" || b == "%" {
                                guard = " && __b->i != 0 && !(__a->i == INT64_MIN && __b->i == -1)"
                                    .to_string();
                            }
                            l.push(format!(
                                "    {{ Val *__a = {}; Val *__b = {}; if (__a->tag == T_INT && __b->tag == T_INT{}) v{} = mk_int(__a->i {} __b->i); else v{} = arith({}, __a, __b, {}); }}",
                                a_s, bb_s, guard, dst, b, dst, c_str(&b), sym
                            ));
                        } else {
                            l.push(format!(
                                "    v{} = arith({}, {}, {}, {});",
                                dst,
                                c_str(&b),
                                a_s,
                                bb_s,
                                sym
                            ));
                        }
                    }
                    "==" | "!=" => {
                        let neg = if b == "!=" { "!" } else { "" };
                        l.push(format!(
                            "    v{} = mk_bool({}(val_eq({}, {})));",
                            dst, neg, a_s, bb_s
                        ));
                    }
                    "<" | "<=" | ">" | ">=" => {
                        let ops = match b.as_str() {
                            "<" => "__c < 0",
                            "<=" => "__c <= 0",
                            ">" => "__c > 0",
                            _ => "__c >= 0",
                        };
                        l.push(format!(
                            "    {{ int __c = val_cmp({}, {}, {}); v{} = mk_bool({}); }}",
                            a_s, bb_s, sym, dst, ops
                        ));
                    }
                    "and" => {
                        l.push(format!(
                            "    v{} = mk_bool(truthy({}) && truthy({}));",
                            dst, a_s, bb_s
                        ));
                    }
                    "or" => {
                        l.push(format!(
                            "    v{} = mk_bool(truthy({}) || truthy({}));",
                            dst, a_s, bb_s
                        ));
                    }
                    "in" => {
                        l.push(format!(
                            "    v{} = mk_bool(val_in({}, {}, {}));",
                            dst, bb_s, a_s, sym
                        ));
                    }
                    _ => {
                        self.errors.push(format!("binop '{}' in {}", b, qname));
                        l.push(format!("    v{} = mk_none();", dst));
                    }
                }
            }
            "unop" => {
                if matches!(ig(inst, "un"), Some(Json::Str(s)) if s == "!") {
                    l.push(format!(
                        "    v{} = mk_bool(!truthy(v{}));",
                        dst,
                        ii(inst, "a")
                    ));
                } else {
                    l.push(format!(
                        "    v{} = negate(v{}, {});",
                        dst,
                        ii(inst, "a"),
                        sym
                    ));
                }
            }
            "range" => {
                let incl = if matches!(ig(inst, "incl"), Some(Json::Bool(true))) {
                    1
                } else {
                    0
                };
                l.push(format!(
                    "    {{ Val *__l = mk_list(NULL, 0); long long __lo = v{}->i; long long __hi = v{}->i + {}; for (long long __k = __lo; __k < __hi; __k++) list_push(__l, mk_int(__k)); v{} = __l; }}",
                    ii(inst, "lo"),
                    ii(inst, "hi"),
                    incl,
                    dst
                ));
            }
            "optprop" => {
                l.push(format!(
                    "    if (!v{} || v{}->tag == T_NONE) return mk_none();",
                    ii(inst, "src"),
                    ii(inst, "src")
                ));
                l.push(format!("    v{} = v{};", dst, ii(inst, "src")));
            }
            "forceunwrap" => {
                l.push(format!(
                    "    if (!v{} || v{}->tag == T_NONE) trap_now(\"E150\", \"force-unwrap (!) of None\", {});",
                    ii(inst, "src"),
                    ii(inst, "src"),
                    sym
                ));
                l.push(format!("    v{} = v{};", dst, ii(inst, "src")));
            }
            "assert" => {
                l.push(format!(
                    "    if (!truthy(v{})) trap_now(\"E170\", \"assertion failed\", {});",
                    ii(inst, "cond"),
                    sym
                ));
            }
            "refine" => {
                let src = format!("v{}", ii(inst, "src"));
                match ig(inst, "lo") {
                    Some(Json::Null) | None => {}
                    Some(_) => {
                        let lo = ii(inst, "lo");
                        let hi = ii(inst, "hi");
                        l.push(format!(
                            "    if ({}->tag == T_INT && ({}->i < {}LL || {}->i > {}LL)) trap_now(\"E112\", \"refined type violated at runtime\", {});",
                            src, src, lo, src, hi, sym
                        ));
                    }
                }
                let min_len = ii_opt(inst, "min_len").unwrap_or(0);
                if min_len != 0 {
                    l.push(format!(
                        "    if (({}->tag == T_STR || {}->tag == T_LIST) && {}->len < {}) trap_now(\"E112\", \"refined type violated at runtime\", {});",
                        src, src, src, min_len, sym
                    ));
                }
            }
            "closure" => {
                let fname = match ig(inst, "fn") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let pairs: Vec<(String, Json)> = match ig(inst, "captures") {
                    Some(Json::Object(p)) => p.clone(),
                    _ => Vec::new(),
                };
                let lid = self.lambda_ids.get(&fname).cloned().unwrap_or(0);
                let names: Vec<String> = pairs.iter().map(|(k, _)| c_str(k)).collect();
                let vals: Vec<String> = pairs
                    .iter()
                    .map(|(_, v)| format!("v{}", v.as_int().map(|i| i as i64).unwrap_or(0)))
                    .collect();
                l.push(format!(
                    "    {{ char *__cn[] = {{{}}}; Val *__cv[] = {{{}}}; v{} = mk_closure({}, {}, __cn, __cv, {}); }}",
                    names.join(", "),
                    vals.join(", "),
                    dst,
                    lid,
                    c_str(&fname),
                    pairs.len()
                ));
            }
            "resultunwrap" => {
                l.push(format!(
                    "    {{ int __e = 0; v{} = result_unwrap(v{}, &__e); if (__e) return v{}; }}",
                    dst,
                    ii(inst, "src"),
                    dst
                ));
            }
            "mockbegin" => {
                let cap = match ig(inst, "cap") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "FS",
                };
                // v0.5: Proc/DB mocks live in the feature C
                // sections (proc_mock_stack/db_mock_stack).
                match cap {
                    "Proc" => l.push(format!(
                        "    proc_mock_push(v{});",
                        ii_opt(inst, "src").unwrap_or(0)
                    )),
                    "DB" => l.push(format!(
                        "    db_mock_push(v{});",
                        ii_opt(inst, "src").unwrap_or(0)
                    )),
                    _ => {
                        let idx = match cap {
                            "FS" => Some(0),
                            "Net" => Some(1),
                            "IO" => Some(2),
                            _ => None,
                        };
                        match idx {
                            Some(i) => l.push(format!(
                                "    mock_push({}, v{});",
                                i,
                                ii_opt(inst, "src").unwrap_or(0)
                            )),
                            None => self.errors.push(format!(
                                "{}.mock in {} (native subset: FS/Net/IO only)",
                                cap, qname
                            )),
                        }
                    }
                }
            }
            "mockend" => {
                let cap = match ig(inst, "cap") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "FS",
                };
                match cap {
                    "Proc" => l.push("    proc_mock_pop();".to_string()),
                    "DB" => l.push("    db_mock_pop();".to_string()),
                    _ => {
                        let idx = match cap {
                            "FS" => Some(0),
                            "Net" => Some(1),
                            "IO" => Some(2),
                            _ => None,
                        };
                        if let Some(i) = idx {
                            l.push(format!("    mock_pop({});", i));
                        }
                    }
                }
            }
            "tasknew" => {
                let mut names: Vec<String> = crate::iarr(inst, "slots")
                    .iter()
                    .map(|s| match s {
                        Json::Str(x) => x.clone(),
                        _ => String::new(),
                    })
                    .collect();
                let task_slot = match ig(inst, "task_slot") {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                names.push(task_slot.clone());
                let snames: Vec<String> = names.iter().map(|n| c_str(&sanitize(n))).collect();
                let mut svals: Vec<String> = reg_list(inst, "args");
                svals.push("mk_none()".to_string());
                let tnames: Vec<String> = ["poller", "state", "done", "running", "result", "waiting", "slots", "state_slot"]
                    .iter()
                    .map(|x| c_str(x))
                    .collect();
                let poller = ig(inst, "poller").cloned().unwrap_or(Json::Null);
                let state_slot = match ig(inst, "state_slot") {
                    Some(Json::Str(s)) if !s.is_empty() => sanitize(s),
                    _ => sanitize("__tstate"),
                };
                l.push(format!(
                    "    {{ Val *__sv[] = {{{}}}; char *__sn[] = {{{}}}; Val *__slots = mk_struct(\"TaskSlots\", __sn, __sv, {}); Val *__tv[] = {{mk_str({}), mk_int(0), mk_int(0), mk_int(0), mk_none(), mk_none(), __slots, mk_str({})}}; char *__tn[] = {{{}}}; Val *__t = mk_struct(\"Task\", __tn, __tv, 8); field_set(__slots, {}, __t, {}); v{} = __t; }}",
                    svals.join(", "),
                    snames.join(", "),
                    names.len(),
                    c_str_json(&poller),
                    c_str(&state_slot),
                    tnames.join(", "),
                    c_str(&sanitize(&task_slot)),
                    sym,
                    dst
                ));
            }
            "taskget" => {
                let name = match ig(inst, "name") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!(
                    "    v{} = task_slot_get(v{}, {});",
                    dst,
                    ii(inst, "obj"),
                    c_str(&sanitize(name))
                ));
            }
            "taskset" => {
                let name = match ig(inst, "name") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "",
                };
                l.push(format!(
                    "    task_slot_set(v{}, {}, v{}, {});",
                    ii(inst, "obj"),
                    c_str(&sanitize(name)),
                    ii(inst, "src"),
                    sym
                ));
            }
            "taskdone" => {
                l.push(format!(
                    "    {{ Val *__t = v{}; field_set(__t, \"done\", mk_int(1), {}); field_set(__t, \"result\", v{}, {}); field_set(__t, \"waiting\", mk_none(), {}); }}",
                    ii(inst, "obj"),
                    sym,
                    ii(inst, "src"),
                    sym,
                    sym
                ));
            }
            "taskcheck" => {
                l.push(format!(
                    "    {{ Val *__in = v{}; Val *__out = v{}; Val *__d = task_field_or_none(__in, \"done\"); if (__d && __d->i) {{ v{} = task_field_or_none(__in, \"result\"); v{} = mk_bool(1); }} else {{ if (__out && __out->tag == T_STRUCT) field_set(__out, \"waiting\", __in, {}); v{} = mk_none(); v{} = mk_bool(0); }} }}",
                    ii(inst, "obj"),
                    ii(inst, "task"),
                    dst,
                    ii(inst, "ready"),
                    sym,
                    dst,
                    ii(inst, "ready")
                ));
            }
            "taskpoll" => {
                l.push(format!(
                    "    v{} = mk_bool(task_poll_once(v{}, {}));",
                    ii(inst, "ready"),
                    ii(inst, "obj"),
                    sym
                ));
                l.push(format!(
                    "    v{} = task_field_or_none(v{}, \"result\");",
                    dst,
                    ii(inst, "obj")
                ));
            }
            "taskawait" => {
                l.push(format!(
                    "    v{} = task_await(v{}, {});",
                    dst,
                    ii(inst, "obj"),
                    sym
                ));
            }
            "mutexnew" if self.threaded => {
                let level = ii_opt(inst, "level").unwrap_or(0);
                l.push(format!(
                    "    v{} = mutex_new_val(v{}, {}LL, {});",
                    dst,
                    ii_opt(inst, "val").unwrap_or(0),
                    level,
                    sym
                ));
            }
            "mutexnew" => {
                let level = ii_opt(inst, "level").unwrap_or(0);
                l.push(format!(
                    "    {{ Val *__vals[] = {{v{}, mk_bool(0), mk_int({})}}; char *__names[] = {{(char*)\"value\", (char*)\"locked\", (char*)\"level\"}}; v{} = mk_struct(\"Mutex\", __names, __vals, 3); }}",
                    ii_opt(inst, "val").unwrap_or(0),
                    level,
                    dst
                ));
            }
            "lock" if self.threaded => {
                l.push(format!(
                    "    v{} = mutex_lock_val(v{}, {});",
                    dst,
                    ii(inst, "obj"),
                    sym
                ));
            }
            "unlock" if self.threaded => {
                l.push(format!(
                    "    v{} = mutex_unlock_val(v{}, {});",
                    dst,
                    ii(inst, "obj"),
                    sym
                ));
            }
            "lock" => {
                l.push(format!(
                    "    {{ Val *__m = v{}; if (!__m || __m->tag != T_STRUCT) trap_now(\"E166\", \"lock of non-mutex value\", {}); Val *__l = field_get(__m, \"locked\", {}); if (__l && __l->i) trap_now(\"E166\", \"mutex already locked (deadlock)\", {}); field_set(__m, \"locked\", mk_bool(1), {}); v{} = mk_none(); }}",
                    ii(inst, "obj"),
                    sym,
                    sym,
                    sym,
                    sym,
                    dst
                ));
            }
            "unlock" => {
                l.push(format!(
                    "    {{ Val *__m = v{}; if (!__m || __m->tag != T_STRUCT) trap_now(\"E166\", \"unlock of non-mutex value\", {}); Val *__l = field_get(__m, \"locked\", {}); if (!__l || !__l->i) trap_now(\"E166\", \"unlock of unlocked mutex\", {}); field_set(__m, \"locked\", mk_bool(0), {}); v{} = mk_none(); }}",
                    ii(inst, "obj"),
                    sym,
                    sym,
                    sym,
                    sym,
                    dst
                ));
            }
            "contractcheck" => {
                let kind = match ig(inst, "kind") {
                    Some(Json::Str(s)) => s.as_str(),
                    _ => "req",
                };
                let code = if kind == "req" { "E171" } else { "E172" };
                l.push(format!(
                    "    if (!truthy(v{})) trap_now(\"{}\", \"{} violated\", {});",
                    ii_opt(inst, "val").unwrap_or(0),
                    code,
                    kind,
                    sym
                ));
            }
            "snapcopy" => {
                l.push(format!(
                    "    v{} = snap_copy(v{});",
                    dst,
                    ii_opt(inst, "src").unwrap_or(0)
                ));
            }
            "parbegin" => {
                l.push("    /* parbegin: branches execute sequentially in branch order on native/WASI */".to_string());
            }
            "parjoin" => {
                let mut pushes = String::new();
                for s in crate::iarr(inst, "slots") {
                    if let Json::Str(x) = s {
                        pushes.push_str(&format!(" list_push(__l, slot_{});", sanitize(x)));
                    }
                }
                l.push(format!(
                    "    {{ Val *__l = mk_list(NULL, 0);{} v{} = __l; }}",
                    pushes, dst
                ));
            }
            "call" => l.extend(self.call(qname, inst, &sym)),
            "callval" => {
                let cargs = reg_list(inst, "args");
                let arr = cargs.join(", ");
                let prop = matches!(ig(inst, "propagate"), Some(Json::Bool(true)));
                let pres = matches!(ig(inst, "presult"), Some(Json::Bool(true)));
                l.push(format!(
                    "    {{ Val *__a[] = {{{}}}; v{} = closure_call(v{}, __a, {}, {}); }}",
                    arr,
                    dst,
                    ii(inst, "fn"),
                    cargs.len(),
                    sym
                ));
                l.push(format!(
                    "    {}",
                    self.err_check(&format!("v{}", dst), prop, pres)
                ));
            }
            "method" => l.extend(self.method(qname, inst, &sym)),
            _ => {
                self.errors.push(format!("RIR op '{}' in {}", op, qname));
                l.push(format!("    v{} = mk_none();", dst));
            }
        }
        l
    }

    fn call(&mut self, qname: &str, inst: &Json, sym: &str) -> Vec<String> {
        let dst = ds(inst);
        let callee = match ig(inst, "callee") {
            Some(Json::Str(s)) => s.clone(),
            _ => String::new(),
        };
        let args = reg_list(inst, "args");
        let prop = matches!(ig(inst, "propagate"), Some(Json::Bool(true)));
        let pres = matches!(ig(inst, "presult"), Some(Json::Bool(true)));
        let typeargs = crate::iarr(inst, "typeargs");
        let short: &str = callee.strip_prefix("std::").unwrap_or(&callee);
        if self.has_fn(&callee) {
            return vec![
                format!("    v{} = {}({});", dst, sy(&callee), args.join(", ")),
                format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
            ];
        }
        let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
        match short {
            "print" => {
                return vec![format!("    v{} = call_print({});", dst, a0)];
            }
            "len" => {
                return vec![format!(
                    "    v{} = mk_int((int64_t)len_of({}, {}));",
                    dst, a0, sym
                )];
            }
            "str" => {
                return vec![format!(
                    "    {{ char __b[4096]; fmt_val({}, __b, sizeof(__b)); v{} = mk_str(__b); }}",
                    a0, dst
                )];
            }
            "redact" => {
                return vec![format!(
                    "    v{} = ({} && ({}->tag == T_STR || {}->tag == T_INT || {}->tag == T_FLOAT)) ? mk_str(\"***\") : {};",
                    dst, a0, a0, a0, a0, a0
                )];
            }
            "fs.read" => {
                return vec![
                    format!("    v{} = fs_read({}->s, {});", dst, a0, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "fs.write" => {
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![
                    format!("    if (mock_depth2[0] > 0) {{ field_set(mock_stack[0][mock_depth2[0]-1], {}->s, {}, {}); v{} = mk_none(); }}", args[0], a1, sym, dst),
                    format!("    else {{ FILE *__f = fopen({}->s, \"w\"); if (!__f) {{ v{} = trap_fallible_ret(\"E904\", \"!FS write failed\", {}); }} else {{ char __b[4096]; fmt_val({}, __b, sizeof(__b)); fputs(__b, __f); fclose(__f); v{} = mk_none(); }} }}", args[0], dst, sym, a1, dst),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "fs.exists" => {
                let a0v = args[0].clone();
                return vec![format!(
                    "    v{} = mk_bool(access({}->s, 0) == 0 || fopen({}->s, \"r\") != NULL);",
                    dst, a0v, a0v
                )];
            }
            "net.get" | "net.post" | "http.get" | "http.post" => {
                return vec![
                    format!("    if (mock_depth2[1] > 0) {{ v{} = mock_str_result(mock_lookup(1, {}->s), \"Net\", {}->s, {}); }} else {{ v{} = trap_fallible_ret(\"E903\", \"capability !Net denied (native backend)\", {}); }}", dst, a0, a0, sym, dst, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "clock.now" => {
                return vec![format!("    v{} = mk_int((int64_t)time(NULL));", dst)];
            }
            "rand.int" => {
                return vec![format!(
                    "    {{ long long __lo = {}->i, __hi = {}->i; if (__hi < __lo) trap_now(\"E152\", \"rand.int: empty range\", {}); v{} = mk_int((int64_t)(__lo + (rand() % (long long)(__hi - __lo + 1)))); }}",
                    args[0], args[1], sym, dst
                )];
            }
            "rand.float" => {
                return vec![format!(
                    "    v{} = mk_float(rand() / (double)RAND_MAX);",
                    dst
                )];
            }
            "env" => {
                return vec![
                    format!(
                        "    {{ Val *__hit = (mock_depth2[2] > 0) ? mock_lookup(2, {}->s) : NULL; if (mock_depth2[2] > 0) {{ if (!__hit) {{ snprintf(trap_buf, sizeof(trap_buf), \"mock !IO miss: no entry for '%s'\", {}->s); v{} = trap_fallible_ret(\"E905\", trap_buf, {}); }} else v{} = __hit; }} else {{ const char *__e = getenv({}->s); v{} = mk_str(__e ? __e : \"\"); }} }}",
                        args[0], args[0], dst, sym, dst, args[0], dst
                    ),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "log.info" => {
                return vec![format!(
                    "    {{ char __b[2048]; fmt_val({}, __b, sizeof(__b)); fprintf(stderr, \"%s\\n\", __b); v{} = mk_none(); }}",
                    args[0], dst
                )];
            }
            "abort" => {
                return vec![format!(
                    "    trap_now(\"E161\", \"abort\", {}); v{} = mk_none();",
                    sym, dst
                )];
            }
            "hash" => {
                return vec![format!(
                    "    v{} = mk_int((int64_t)hash_value({}));",
                    dst, a0
                )];
            }
            "json.encode" => {
                return vec![format!(
                    "    v{} = mk_str(json_encode({}));",
                    dst, a0
                )];
            }
            // v0.5 std batteries (feature C sections emitted by
            // gen.rs when used; fallible traps -> err_check).
            "proc.run" => {
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![
                    format!("    v{} = proc_run({}, {}, {});", dst, a0, a1, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "regex.is_match" | "regex.find" | "regex.find_all" => {
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                let fname = match short {
                    "regex.is_match" => "regex_is_match",
                    "regex.find" => "regex_find",
                    _ => "regex_find_all",
                };
                return vec![
                    format!("    v{} = {}({}, {}, {});", dst, fname, a0, a1, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "regex.replace" => {
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                let a2 = args.get(2).cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![
                    format!("    v{} = regex_replace({}, {}, {}, {});", dst, a0, a1, a2, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "db.open" => {
                return vec![
                    format!("    v{} = db_open({}, {});", dst, a0, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "db.exec" | "db.query" => {
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                let a2 = args.get(2).cloned().unwrap_or_else(|| "mk_none()".to_string());
                let fname = if short == "db.exec" { "db_exec" } else { "db_query" };
                return vec![
                    format!("    v{} = {}({}, {}, {}, {});", dst, fname, a0, a1, a2, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "db.close" => {
                return vec![
                    format!("    v{} = db_close({}, {});", dst, a0, sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            "__enum_tag" => {
                return vec![format!(
                    "    {{ Val *__tg = dict_get_str({}, \"tag\"); v{} = (__tg && __tg->tag == T_STR) ? mk_str(__tg->s) : (({} && {}->tag == T_ENUM) ? mk_str({}->s) : mk_none()); }}",
                    a0, dst, a0, a0, a0
                )];
            }
            "json.decode" => {
                let tname = match typeargs.first() {
                    Some(Json::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                let tname = if self.prog.enums.contains_key(&tname) {
                    "enum".to_string()
                } else if tname.len() >= 2
                    && tname.starts_with('[')
                    && tname.ends_with(']')
                    && self.prog.enums.contains_key(&tname[1..tname.len() - 1])
                {
                    "[enum]".to_string()
                } else {
                    tname
                };
                return vec![
                    format!("    v{} = json_decode({}->s, {}, {});", dst, a0, c_str(&tname), sym),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
            _ => {}
        }
        let shortname = callee
            .rsplit("::")
            .next()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("");
        for (q, _) in self.fns.iter() {
            if q.ends_with(&format!("::{}", shortname)) {
                return vec![
                    format!("    v{} = {}({});", dst, sy(q), args.join(", ")),
                    format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
                ];
            }
        }
        if short == "Ok" || short == "Err" {
            return vec![
                format!(
                    "    v{} = mk_result({}, {});",
                    dst,
                    if short == "Ok" { 1 } else { 0 },
                    a0
                ),
                format!("    {}", self.err_check(&format!("v{}", dst), prop, pres)),
            ];
        }
        // v0.5 payload-enum variant construction (`Int(5)` when Int
        // is a variant of exactly one payload enum): build the
        // {__type__, tag, value} dict interp produces.
        if args.len() == 1 {
            let mut found: Option<String> = None;
            let mut ambiguous = false;
            for en in &self.prog.payload_enums {
                if let Some(vs) = self.prog.enums.get(en) {
                    if vs.iter().any(|v| v == short) {
                        if found.is_some() {
                            ambiguous = true;
                            break;
                        }
                        found = Some(en.clone());
                    }
                }
            }
            if !ambiguous {
                if let Some(en) = found {
                    return vec![
                        format!("    v{} = mk_dict();", dst),
                        format!(
                            "    dict_set(v{}, mk_str(\"__type__\"), mk_str({}));",
                            dst,
                            c_str(&en)
                        ),
                        format!(
                            "    dict_set(v{}, mk_str(\"tag\"), mk_str({}));",
                            dst,
                            c_str(short)
                        ),
                        format!("    dict_set(v{}, mk_str(\"value\"), {});", dst, a0),
                    ];
                }
            }
        }
        self.errors.push(format!("call to '{}' in {}", callee, qname));
        vec![format!("    v{} = mk_none();", dst)]
    }

    fn method(&mut self, qname: &str, inst: &Json, sym: &str) -> Vec<String> {
        let dst = ds(inst);
        let obj = format!("v{}", ii(inst, "obj"));
        let method = match ig(inst, "method") {
            Some(Json::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let args = reg_list(inst, "args");
        let m = method.as_deref().unwrap_or("");
        match m {
            "len" => {
                return vec![format!(
                    "    v{} = mk_int((int64_t)len_of({}, {}));",
                    dst, obj, sym
                )];
            }
            "push" | "append" => {
                return vec![format!(
                    "    if ({}->tag != T_LIST) trap_now(\"E153\", \"push on non-list\", {});    list_push({}, {}); v{} = mk_none();",
                    obj, sym, obj, args[0], dst
                )];
            }
            "pop" => {
                return vec![format!(
                    "    {{ Val *__r = mk_none(); if ({}->tag == T_LIST && {}->len > 0) {{ __r = {}->elems[{}->len - 1]; {}->len--; }} v{} = __r; }}",
                    obj, obj, obj, obj, obj, dst
                )];
            }
            "slice" => {
                return vec![format!(
                    "    {{ long __lo = {} ? (long){}->i : 0; long __hi = {} ? (long){}->i : {}->len; long __n = {}->len; if (__lo < 0) __lo = 0; if (__lo > __n) __lo = __n; if (__hi < 0) __hi = 0; if (__hi > __n) __hi = __n; if (__hi < __lo) __hi = __lo; if ({}->tag == T_STR) v{} = mk_strn({}->s + __lo, __hi - __lo); else v{} = mk_list({}->elems + __lo, __hi - __lo); }}",
                    args[0], args[0], args[1], args[1], obj, obj, obj, dst, obj, dst, obj
                )];
            }
            "contains" => {
                let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![format!(
                    "    v{} = mk_bool(val_in({}, {}, {}));",
                    dst, obj, a0, sym
                )];
            }
            "sum" => {
                return vec![format!(
                    "    {{ Val *__t = mk_int(0); for (long k = 0; k < {}->len; k++) __t = arith(\"+\", __t, {}->elems[k], {}); v{} = __t; }}",
                    obj, obj, sym, dst
                )];
            }
            "iter" => {
                return vec![format!(
                    "    v{} = mk_list({}->elems, {}->len);",
                    dst, obj, obj
                )];
            }
            "keys" => {
                return vec![format!(
                    "    {{ Val *__l = mk_list(NULL, 0); if ({} && {}->tag == T_DICT) {{ for (long k = 0; k < {}->len; k++) list_push(__l, {}->dkeys[k]); }} else if ({} && {}->tag == T_STRUCT) {{ for (long k = 0; k < {}->len; k++) list_push(__l, mk_str({}->fnames[k])); }} v{} = __l; }}",
                    obj, obj, obj, obj, obj, obj, obj, obj, dst
                )];
            }
            "values" => {
                return vec![format!(
                    "    v{} = mk_list({}->elems, {}->len);",
                    dst, obj, obj
                )];
            }
            "get" => {
                if args.is_empty() {
                    return vec![format!(
                        "    v{} = field_get({}, \"value\", {});",
                        dst, obj, sym
                    )];
                }
                let dflt = args.get(1).cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![format!(
                    "    {{ Val *__r = NULL; if ({} && {}->tag == T_DICT) __r = dict_get({}, {}); else if ({} && {}->tag == T_STRUCT && {}->tag == T_STR) {{ for (long k = 0; k < {}->len; k++) if (!strcmp({}->fnames[k], {}->s)) {{ __r = {}->elems[k]; break; }} }} v{} = __r ? __r : {}; }}",
                    obj, obj, obj, args[0], obj, obj, args[0], obj, obj, args[0], obj, dst, dflt
                )];
            }
            "set" => {
                return vec![format!(
                    "    field_set({}, \"value\", {}, {}); v{} = mk_none();",
                    obj, args[0], sym, dst
                )];
            }
            "join" => {
                return vec![format!(
                    "    {{ char *__acc = (char*)malloc(8192); *__acc = 0; size_t __o = 0; for (long k = 0; k < {}->len; k++) {{ char __b[1024]; fmt_val({}->elems[k], __b, sizeof(__b)); if (k) {{ strcpy(__acc + __o, {}->s); __o += strlen({}->s); }} strcpy(__acc + __o, __b); __o += strlen(__b); }} v{} = mk_strn(__acc, __o); }}",
                    obj, obj, args[0], args[0], dst
                )];
            }
            "upper" | "lower" | "strip" | "trim" => {
                let fnname = match m {
                    "upper" => Some("toupper"),
                    "lower" => Some("tolower"),
                    _ => None,
                };
                if let Some(f) = fnname {
                    return vec![format!(
                        "    {{ char *__b = strdup({}->s); for (char *__p = __b; *__p; __p++) *__p = {}((unsigned char)*__p); v{} = mk_str(__b); }}",
                        obj, f, dst
                    )];
                }
                return vec![format!(
                    "    {{ const char *__p = {}->s; while (*__p == ' ' || *__p == '\\t' || *__p == '\\n') __p++; const char *__e = __p + strlen(__p); while (__e > __p && (__e[-1] == ' ' || __e[-1] == '\\t' || __e[-1] == '\\n')) __e--; v{} = mk_strn(__p, (size_t)(__e - __p)); }}",
                    obj, dst
                )];
            }
            "split" => {
                return vec![format!(
                    "    {{ Val *__l = mk_list(NULL, 0); const char *__sep = {}->s; const char *__cur = {}->s; if (!__sep || !*__sep) {{ v{} = __l; }} else {{ while (1) {{ const char *__hit = strstr(__cur, __sep); if (!__hit) {{ list_push(__l, mk_strn(__cur, strlen(__cur))); break; }} list_push(__l, mk_strn(__cur, (size_t)(__hit - __cur))); __cur = __hit + strlen(__sep); }} v{} = __l; }} }}",
                    args[0], obj, dst, dst
                )];
            }
            "insert" => {
                let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
                let a1 = args.get(1).cloned().unwrap_or_else(|| "mk_bool(1)".to_string());
                return vec![format!(
                    "    {{ int __ex = 0; if ({} && {}->tag == T_DICT) __ex = dict_set({}, {}, {}); else trap_now(\"E153\", \"insert on non-dict\", {}); v{} = mk_bool(!__ex); }}",
                    obj, obj, obj, a0, a1, sym, dst
                )];
            }
            "add" => {
                let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![format!(
                    "    {{ if ({} && {}->tag == T_DICT) dict_set({}, {}, mk_bool(1)); else trap_now(\"E153\", \"add on non-dict\", {}); v{} = mk_none(); }}",
                    obj, obj, obj, a0, sym, dst
                )];
            }
            "remove" => {
                let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
                return vec![format!(
                    "    {{ int __ex = 0; if ({} && {}->tag == T_DICT) __ex = dict_del({}, {}); else trap_now(\"E153\", \"remove on non-dict\", {}); v{} = mk_bool(__ex); }}",
                    obj, obj, obj, a0, sym, dst
                )];
            }
            "is_ok" | "is_err" | "unwrap_or" => {
                let a0 = args.first().cloned().unwrap_or_else(|| "mk_none()".to_string());
                let tail = match m {
                    "is_ok" => format!("v{} = mk_bool(__t == 1);", dst),
                    "is_err" => format!("v{} = mk_bool(__t == 0);", dst),
                    _ => format!(
                        "{{ Val *__v = dict_get_str({}, \"value\"); v{} = (__t == 1 && __v) ? __v : {}; }}",
                        obj, dst, a0
                    ),
                };
                return vec![format!(
                    "    {{ int __t = result_tag({}); if (__t < 0) trap_now(\"E153\", \"{} on non-Result\", {}); {} }}",
                    obj, m, sym, tail
                )];
            }
            "map" | "filter" => {
                let a0 = args
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "mk_none()".to_string());
                let elem = format!(
                    "({} && {}->tag == T_DICT) ? {}->dkeys[k] : ({} && {}->tag == T_STR) ? mk_strn({}->s + k, 1) : {}->elems[k]",
                    obj, obj, obj, obj, obj, obj, obj
                );
                if m == "map" {
                    return vec![format!(
                        "    {{ Val *__l = mk_list(NULL, 0); for (long k = 0; k < {}->len; k++) {{ Val *__e = {}; Val *__a1[] = {{ __e }}; Val *__r = closure_call({}, __a1, 1, {}); if (__r && __r->tag == T_ERR) return __r; list_push(__l, __r); }} v{} = __l; }}",
                        obj, elem, a0, sym, dst
                    )];
                }
                return vec![format!(
                    "    {{ Val *__l = mk_list(NULL, 0); for (long k = 0; k < {}->len; k++) {{ Val *__e = {}; Val *__a1[] = {{ __e }}; Val *__r = closure_call({}, __a1, 1, {}); if (__r && __r->tag == T_ERR) return __r; if (truthy(__r)) list_push(__l, __e); }} v{} = __l; }}",
                    obj, elem, a0, sym, dst
                )];
            }
            _ => {}
        }
        let derive_suffix: Option<&str> = match m {
            "eq" | "equals" => Some("eq"),
            "hash" => Some("hash"),
            "to_json" => Some("to_json"),
            "to_cli" => Some("to_cli"),
            "to_sql_params" => Some("to_sql_params"),
            _ => None,
        };
        if let Some(suffix) = derive_suffix {
            let mut lines: Vec<String> = vec![format!("    v{} = mk_none();", dst)];
            let mut found = false;
            let mut fnames: Vec<String> = self.fns.iter().map(|(k, _)| k.clone()).collect();
            fnames.sort();
            for q in &fnames {
                let short = q.rsplit("::").next().unwrap_or("");
                let mark = format!("__{}", suffix);
                if short.ends_with(&mark) {
                    let tname = &short[..short.len() - mark.len()];
                    let mut call_args: Vec<String> = vec![obj.clone()];
                    call_args.extend(args.iter().cloned());
                    if let Some(vs) = self.prog.enums.get(tname) {
                        if !vs.is_empty() {
                            let mem: Vec<String> = vs
                                .iter()
                                .map(|v| format!("!strcmp({}->s, {})", obj, c_str(v)))
                                .collect();
                            lines.push(format!(
                                "    if ({} && {}->tag == T_ENUM && ({})) v{} = {}({});",
                                obj,
                                obj,
                                mem.join(" || "),
                                dst,
                                sy(q),
                                call_args.join(", ")
                            ));
                        }
                    } else {
                        lines.push(format!(
                            "    if ({} && {}->tag == T_STRUCT && !strcmp({}->s, {})) v{} = {}({});",
                            obj,
                            obj,
                            obj,
                            c_str(tname),
                            dst,
                            sy(q),
                            call_args.join(", ")
                        ));
                    }
                    found = true;
                }
            }
            if found {
                return lines;
            }
        }
        let mname = method.clone().unwrap_or_else(|| "None".to_string());
        self.errors
            .push(format!("method '.{}' in {}", mname, qname));
        vec![format!("    v{} = mk_none();", dst)]
    }
}
