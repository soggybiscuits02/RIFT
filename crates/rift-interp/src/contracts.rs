//! Runtime contract evaluator — transcription of
//! `src/rift/contracts.py`.
//!
//! `_eval` returns either a RiftTrap (propagated as-is) or a plain
//! evaluation error (CPython exception text), which `eval_contract`
//! wraps as E171 "{kind} evaluation error". Falsy results become
//! E171 (req) / E172 (ens) with the first-24-bindings detail.

use rift_core::ast::{Expr, ExprItem, ExprValue};
use rift_core::json::{py_float_repr, py_str_repr, Json};

use crate::trap::{RiftTrap, TResult};
use crate::val::{
    fmt_value, py_binop_raw, py_contains, py_index, py_int, py_len, shallow, str_head, truthy,
    Value,
};

pub enum EvalErr {
    Trap(RiftTrap),
    Msg(String),
}

type EResult<T> = Result<T, EvalErr>;

fn trap(code: &str, msg: String, sym: &str) -> EvalErr {
    EvalErr::Trap(RiftTrap::new(code, msg, sym))
}

pub fn env_get(env: &[(String, Value)], name: &str) -> Option<Value> {
    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

pub fn eval_contract(expr: &Expr, env: &[(String, Value)], sym: &str, kind: &str) -> TResult<Value> {
    let v = match eval(expr, env, sym) {
        Ok(v) => v,
        Err(EvalErr::Trap(t)) => return Err(t),
        Err(EvalErr::Msg(e)) => {
            return Err(RiftTrap::with_detail(
                "E171",
                format!("{} evaluation error: {}", kind, e),
                sym,
                vec![
                    ("kind".to_string(), Json::Str(kind.to_string())),
                    ("line".to_string(), Json::Int(expr.span.line as i128)),
                ],
            ))
        }
    };
    if !truthy(&v) {
        let bindings: Vec<(String, Json)> = env
            .iter()
            .take(24)
            .filter(|(k, _)| !k.starts_with("__"))
            .map(|(k, x)| (k.clone(), Json::Str(str_head(&fmt_value(x), 80))))
            .collect();
        return Err(RiftTrap::with_detail(
            if kind == "req" { "E171" } else { "E172" },
            format!("{} violated", kind),
            sym,
            vec![
                ("kind".to_string(), Json::Str(kind.to_string())),
                ("line".to_string(), Json::Int(expr.span.line as i128)),
                ("bindings".to_string(), Json::Object(bindings)),
            ],
        ));
    }
    Ok(v)
}

fn is_upper_word(s: &str) -> bool {
    // Python str.isupper(): at least one cased char, all cased upper.
    let mut any_cased = false;
    for c in s.chars() {
        if c.is_uppercase() {
            any_cased = true;
        } else if c.is_lowercase() {
            return false;
        }
    }
    any_cased
}

fn item_expr(it: &ExprItem) -> Option<&Expr> {
    match it {
        ExprItem::Expr(e) => Some(e),
        _ => None,
    }
}

fn eval(expr: &Expr, env: &[(String, Value)], sym: &str) -> EResult<Value> {
    match expr.kind.as_str() {
        "int" => match expr.value {
            ExprValue::Int(i) => Ok(Value::Int(i)),
            _ => Ok(Value::None),
        },
        "float" => match expr.value {
            ExprValue::Float(f) => Ok(Value::Float(f)),
            _ => Ok(Value::None),
        },
        "str" => Ok(Value::Str(expr.value.as_str().unwrap_or("").to_string())),
        "bool" => match expr.value {
            ExprValue::Bool(b) => Ok(Value::Bool(b)),
            _ => Ok(Value::Bool(false)),
        },
        "none" => Ok(Value::None),
        "var" => {
            let name = expr.value.as_str().unwrap_or("");
            if let Some(v) = env_get(env, name) {
                return Ok(v);
            }
            if is_upper_word(&name[..name.char_indices().nth(1).map(|(i, _)| i).unwrap_or(name.len())]) {
                return Ok(Value::Enum(name.to_string()));
            }
            Err(trap("E102", format!("contract: unknown '{}'", name), sym))
        }
        "old" => {
            let inner = expr.items.first().and_then(item_expr);
            let old_pairs: Vec<(Value, Value)> = match env_get(env, "__old__") {
                Some(Value::Dict(rc)) => rc.borrow().clone(),
                _ => Vec::new(),
            };
            match inner {
                Some(inner) if inner.kind == "var" => {
                    let name = inner.value.as_str().unwrap_or("");
                    if let Some(v) = crate::val::dget(
                        &old_pairs,
                        &Value::Str(name.to_string()),
                    ) {
                        return Ok(v);
                    }
                    Ok(env_get(env, name).unwrap_or(Value::None))
                }
                Some(inner) => {
                    let key = old_key(inner);
                    if let Some(v) =
                        crate::val::dget(&old_pairs, &Value::Str(key))
                    {
                        return Ok(v);
                    }
                    eval(inner, env, sym)
                }
                None => Err(trap("E102", "contract: old() needs an argument".to_string(), sym)),
            }
        }
        "paren" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            eval(a, env, sym)
        }
        "list" => {
            let mut out = Vec::new();
            for it in &expr.items {
                if let ExprItem::Expr(e) = it {
                    out.push(eval(e, env, sym)?);
                }
            }
            Ok(Value::list_new(out))
        }
        "dict" => {
            let mut pairs: Vec<(Value, Value)> = Vec::new();
            for it in &expr.items {
                if let ExprItem::Pair(a, b) = it {
                    let k = eval(a, env, sym)?;
                    if !crate::val::is_hashable(&k) {
                        return Err(EvalErr::Msg(format!(
                            "unhashable type: '{}'",
                            crate::val::py_type_name(&k)
                        )));
                    }
                    let v = eval(b, env, sym)?;
                    crate::val::dset(&mut pairs, k, v);
                }
            }
            Ok(Value::dict_from_pairs(pairs))
        }
        "field" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let obj = eval(a, env, sym)?;
            let field = expr.value.as_str().unwrap_or("");
            match crate::val::dget_str(&obj, field) {
                Some(v) => Ok(v),
                None => {
                    // Python: isinstance(obj, dict) and field in obj
                    if matches!(obj, Value::Dict(_)) && crate::val::dhas_str(&obj, field) {
                        Ok(crate::val::dget_str(&obj, field).unwrap())
                    } else {
                        Err(trap("E151", format!("contract: no field '{}'", field), sym))
                    }
                }
            }
        }
        "index" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let b = expr.b.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let arr = eval(a, env, sym)?;
            let idx = eval(b, env, sym)?;
            py_index(&arr, &idx).map_err(EvalErr::Msg)
        }
        "range" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let b = expr.b.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let lo = py_int(&eval(a, env, sym)?).map_err(EvalErr::Msg)?;
            let hi = py_int(&eval(b, env, sym)?).map_err(EvalErr::Msg)?;
            let end = if expr.value.as_str() == Some("..=") { hi + 1 } else { hi };
            Ok(Value::list_new((lo..end).map(Value::Int).collect()))
        }
        "unop" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let v = eval(a, env, sym)?;
            if expr.value.as_str() == Some("!") {
                Ok(Value::Bool(!truthy(&v)))
            } else {
                match &v {
                    Value::Int(i) => Ok(Value::Int(-i)),
                    Value::Bool(b) => Ok(Value::Int(if *b { -1 } else { 0 })),
                    Value::Float(f) => Ok(Value::Float(-f)),
                    _ => Err(EvalErr::Msg(format!(
                        "bad operand type for unary -: '{}'",
                        crate::val::py_type_name(&v)
                    ))),
                }
            }
        }
        "binop" => {
            let op = expr.value.as_str().unwrap_or("").to_string();
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let b = expr.b.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            match op.as_str() {
                "and" => {
                    let x = eval(a, env, sym)?;
                    if !truthy(&x) {
                        return Ok(Value::Bool(false));
                    }
                    // Python: bool(a) and bool(b)
                    return Ok(Value::Bool(truthy(&eval(b, env, sym)?)));
                }
                "or" => {
                    let x = eval(a, env, sym)?;
                    if truthy(&x) {
                        return Ok(Value::Bool(true));
                    }
                    return Ok(Value::Bool(truthy(&eval(b, env, sym)?)));
                }
                _ => {}
            }
            let x = eval(a, env, sym)?;
            let y = eval(b, env, sym)?;
            match py_binop_raw(&op, &x, &y) {
                Ok(v) => Ok(v),
                Err(e) => {
                    if let Some(rest) = e.strip_prefix("__unknown_op__:") {
                        Err(trap("E199", format!("contract: bad op {}", rest), sym))
                    } else {
                        Err(EvalErr::Msg(e))
                    }
                }
            }
        }
        "opt" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            eval(a, env, sym)?;
            eval(a, env, sym)
        }
        "force" => {
            let a = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
            let v = eval(a, env, sym)?;
            if v.is_none() {
                Err(trap("E150", "contract: force-unwrap of None".to_string(), sym))
            } else {
                Ok(v)
            }
        }
        "call" => {
            let callee = expr.a.as_ref().ok_or_else(|| EvalErr::Msg("missing a".into()))?;
            let first_arg = expr.items.first().and_then(item_expr);
            if callee.kind == "field" && callee.value.as_str() == Some("len") {
                let a = callee.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
                let v = eval(a, env, sym)?;
                return py_len(&v).map(Value::Int).map_err(EvalErr::Msg);
            }
            if callee.kind == "var" && callee.value.as_str() == Some("len") {
                if let Some(fa) = first_arg {
                    let v = eval(fa, env, sym)?;
                    return py_len(&v).map(Value::Int).map_err(EvalErr::Msg);
                }
            }
            if callee.kind == "var" && callee.value.as_str() == Some("Some") {
                if let Some(fa) = first_arg {
                    return eval(fa, env, sym);
                }
            }
            if callee.kind == "field" && callee.value.as_str() == Some("contains") {
                if let Some(fa) = first_arg {
                    let a = callee.a.as_ref().ok_or_else(|| EvalErr::Msg("missing operand".into()))?;
                    let obj = eval(a, env, sym)?;
                    let item = eval(fa, env, sym)?;
                    return py_contains(&obj, &item).map(Value::Bool).map_err(EvalErr::Msg);
                }
            }
            Err(trap("E104", "contract: unsupported call".to_string(), sym))
        }
        other => Err(trap(
            "E199",
            format!("contract: unsupported expression '{}'", other),
            sym,
        )),
    }
}

// ------------------------------------------------------------ old() keys
fn value_repr(v: &ExprValue) -> String {
    match v {
        ExprValue::None => "None".to_string(),
        ExprValue::Int(i) => format!("{}", i),
        ExprValue::Float(f) => py_float_repr(*f),
        ExprValue::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        ExprValue::Str(s) | ExprValue::Name(s) | ExprValue::Op(s) => py_str_repr(s),
    }
}

/// `old_key` for a bare variable name (the key `old_key` produces
/// for a `var` expr) — used by the prover's summary substitution,
/// which only has parameter names, not exprs.
pub(crate) fn old_var_key(name: &str) -> String {
    format!("var:{}", py_str_repr(name))
}

pub fn old_key(expr: &Expr) -> String {
    match expr.kind.as_str() {
        "int" | "float" | "str" | "bool" | "var" => {
            format!("{}:{}", expr.kind, value_repr(&expr.value))
        }
        "none" => "none:".to_string(),
        "paren" => match &expr.a {
            Some(a) => old_key(a),
            None => "paren:|None".to_string(),
        },
        _ => {
            let mut parts: Vec<String> = vec![expr.kind.clone(), value_repr(&expr.value)];
            if let Some(a) = &expr.a {
                parts.push(old_key(a));
            }
            if let Some(b) = &expr.b {
                parts.push(old_key(b));
            }
            for it in &expr.items {
                match it {
                    ExprItem::Expr(e) => parts.push(old_key(e)),
                    ExprItem::Pair(a, b) => {
                        parts.push(old_key(a));
                        parts.push(old_key(b));
                    }
                    ExprItem::Case(_) => {}
                }
            }
            parts.join("|")
        }
    }
}

fn walk<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    out.push(expr);
    if let Some(a) = &expr.a {
        walk(a, out);
    }
    if let Some(b) = &expr.b {
        walk(b, out);
    }
    for it in &expr.items {
        match it {
            ExprItem::Expr(e) => walk(e, out),
            ExprItem::Pair(a, b) => {
                walk(a, out);
                walk(b, out);
            }
            ExprItem::Case(c) => match &c.payload {
                rift_core::ast::CasePayload::Expr(e) => walk(e, out),
                rift_core::ast::CasePayload::Block(_) => {}
            },
        }
    }
}

/// Distinct inner expressions of every `old(...)` in the ens clauses,
/// first-seen order (Python dict `seen`).
pub fn extract_old_args(enss: &[Expr]) -> Vec<(String, Expr)> {
    let mut seen: Vec<(String, Expr)> = Vec::new();
    for e in enss {
        let mut nodes = Vec::new();
        walk(e, &mut nodes);
        for node in nodes {
            if node.kind == "old" {
                if let Some(inner) = node.items.first().and_then(item_expr) {
                    let key = old_key(inner);
                    if !seen.iter().any(|(k, _)| *k == key) {
                        seen.push((key, inner.clone()));
                    }
                }
            }
        }
    }
    seen
}

/// Pre-call snapshot for old(): eval each distinct old(e) against
/// the entry env. RiftTrap failures are skipped (the Python
/// `except RiftTrap: continue`); plain evaluation errors become an
/// E171 (the Python oracle crashes there — unreachable in tests).
pub fn make_old_env(enss: &[Expr], env: &[(String, Value)], sym: &str) -> TResult<Value> {
    let mut pairs: Vec<(Value, Value)> = Vec::new();
    for (key, inner) in extract_old_args(enss) {
        let v = match eval(&inner, env, sym) {
            Ok(v) => shallow(&v),
            Err(EvalErr::Trap(_)) => continue,
            Err(EvalErr::Msg(e)) => {
                return Err(RiftTrap::with_detail(
                    "E171",
                    format!("ens evaluation error: {}", e),
                    sym,
                    vec![("kind".to_string(), Json::Str("ens".to_string()))],
                ))
            }
        };
        crate::val::dset(&mut pairs, Value::Str(key), v.clone());
        if inner.kind == "var" {
            let name = inner.value.as_str().unwrap_or("").to_string();
            crate::val::dset(&mut pairs, Value::Str(name), v);
        }
    }
    Ok(Value::dict_from_pairs(pairs))
}
