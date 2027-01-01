//! Canonical formatter (docs/rust-port.md §3.4) — transcription of
//! `fmt.py`. One byte-exact text per AST: `content_hash(format_item)`
//! keys the store, so output must be byte-identical to Python's
//! `format_source` on the golden corpus.

use crate::ast::*;
use crate::json::{dumps_str, py_float_repr};
use crate::parser::{parse_source, SourceError};

fn prec_of(op: &str) -> i32 {
    match op {
        "or" => 1,
        "and" => 2,
        "==" | "!=" => 3,
        "<" | "<=" | ">" | ">=" => 4,
        "+" | "-" => 5,
        "*" | "/" | "%" | "&" | "^" => 6,
        ".." | "..=" => 2,
        _ => 5,
    }
}

fn str_lit(s: &str) -> String {
    if s.contains('\n') && !s.contains("\"\"\"") {
        format!("\"\"\"{}\"\"\"", s)
    } else {
        dumps_str(s, false)
    }
}

fn tyarg_text(a: &TyArg) -> String {
    match a {
        TyArg::Ref(r) => format_type(Some(r)),
        TyArg::Int(i) => i.to_string(),
        TyArg::Attr(a) => a.text.clone(),
        TyArg::Text(s) => s.clone(),
    }
}

pub fn format_type(ty: Option<&TyRef>) -> String {
    let ty = match ty {
        None => return "u64".to_string(),
        Some(t) => t,
    };
    let prefix = if ty.own == "~" {
        "~"
    } else if ty.own == "own" {
        "own "
    } else {
        ""
    };
    let mut out: String;
    if ty.name == "list" {
        let inner = match ty.args.first() {
            Some(a) => tyarg_text(a),
            None => "any".to_string(),
        };
        out = format!("{}[{}]", prefix, inner);
    } else if ty.name == "enum" {
        let parts: Vec<String> = ty.args.iter().map(tyarg_text).collect();
        out = format!("{}enum[{}]", prefix, parts.join(", "));
    } else if ty.name == "fn" && !ty.args.is_empty() {
        let params: Vec<String> = ty.args[..ty.args.len() - 1]
            .iter()
            .map(tyarg_text)
            .collect();
        out = format!(
            "{}fn({}) -> {}",
            prefix,
            params.join(", "),
            tyarg_text(&ty.args[ty.args.len() - 1])
        );
    } else if ty.name == "vec" && ty.args.len() >= 2 {
        out = format!(
            "{}vec[{}, {}]",
            prefix,
            tyarg_text(&ty.args[0]),
            tyarg_text(&ty.args[1])
        );
    } else {
        out = format!("{}{}", prefix, ty.name);
        if !ty.args.is_empty() {
            let parts: Vec<String> = ty.args.iter().map(tyarg_text).collect();
            out.push_str(&format!("[{}]", parts.join(", ")));
        }
    }
    if ty.opt {
        out.push('?');
    }
    out
}

fn expr_prec(e: &Expr) -> i32 {
    match e.kind.as_str() {
        "binop" => e.value.as_str().map(prec_of).unwrap_or(5),
        "range" => 2,
        "unop" => 7,
        "call" | "index" | "field" | "opt" | "force" => 8,
        _ => 9,
    }
}

pub fn format_expr(e: &Expr, ind: usize, ctx_prec: i32) -> String {
    let out = expr_text(e, ind);
    if expr_prec(e) < ctx_prec {
        format!("({})", out)
    } else {
        out
    }
}

fn expr_or_none(e: &Option<Box<Expr>>, ind: usize) -> String {
    match e {
        Some(x) => format_expr(x, ind, 0),
        None => "None".to_string(),
    }
}

fn value_str(e: &Expr) -> String {
    e.value.as_str().unwrap_or("").to_string()
}

fn expr_text(e: &Expr, ind: usize) -> String {
    let k = e.kind.as_str();
    match k {
        "hole" => "???".to_string(),
        "setlit" => {
            let parts: Vec<String> = e
                .items
                .iter()
                .filter_map(|it| {
                    if let ExprItem::Expr(x) = it {
                        Some(format_expr(x, ind, 0))
                    } else {
                        None
                    }
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        "try" => format!("try {}", expr_or_none_ctx(&e.a, ind, 8)),
        "int" => match &e.value {
            ExprValue::Int(i) => i.to_string(),
            _ => "None".to_string(),
        },
        "float" => match &e.value {
            ExprValue::Float(f) => py_float_repr(*f),
            _ => "None".to_string(),
        },
        "str" => match &e.value {
            ExprValue::Str(s) => str_lit(s),
            _ => "None".to_string(),
        },
        "bool" => match &e.value {
            ExprValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            _ => "None".to_string(),
        },
        "none" => "None".to_string(),
        "var" => value_str(e),
        "paren" => match &e.a {
            Some(a) => expr_text(a, ind),
            None => "None".to_string(),
        },
        "old" => {
            let inner = match e.items.first() {
                Some(ExprItem::Expr(x)) => format_expr(x, ind, 0),
                _ => String::new(),
            };
            format!("old({})", inner)
        }
        "list" => {
            let parts: Vec<String> = e
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Expr(x) => Some(format_expr(x, ind, 0)),
                    _ => None,
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        "par" => {
            let parts: Vec<String> = e
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Expr(x) => Some(format_expr(x, ind, 0)),
                    _ => None,
                })
                .collect();
            format!("par [{}]", parts.join(", "))
        }
        "await" => format!("await {}", expr_or_none_ctx(&e.a, ind, 8)),
        "dict" => {
            let parts: Vec<String> = e
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Pair(a, b) => {
                        Some(format!("{}: {}", format_expr(a, ind, 0), format_expr(b, ind, 0)))
                    }
                    _ => None,
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        "field" => format!("{}.{}", expr_or_none_ctx(&e.a, ind, 8), value_str(e)),
        "index" => format!(
            "{}[{}]",
            expr_or_none_ctx(&e.a, ind, 8),
            expr_or_none(&e.b, ind)
        ),
        "opt" => format!("{}?", expr_or_none_ctx(&e.a, ind, 8)),
        "force" => format!("{}!", expr_or_none_ctx(&e.a, ind, 8)),
        "unop" => {
            let a_is_binop = e.a.as_ref().map(|a| a.kind == "binop").unwrap_or(false);
            let op = if e.value.as_str() == Some("!") && a_is_binop {
                "not ".to_string()
            } else {
                value_str(e)
            };
            format!("{}{}", op, expr_or_none_ctx(&e.a, ind, 7))
        }
        "binop" => {
            let op = value_str(e);
            let p = prec_of(&op);
            let left = expr_or_none_ctx(&e.a, ind, p);
            let right_prec = p
                + if matches!(op.as_str(), "-" | "/" | "%" | "<" | ">" | "==" | "!=") {
                    1
                } else {
                    0
                };
            let right = expr_or_none_ctx(&e.b, ind, right_prec);
            format!("{} {} {}", left, op, right)
        }
        "range" => format!(
            "{}{}{}",
            expr_or_none_ctx(&e.a, ind, 3),
            value_str(e),
            expr_or_none_ctx(&e.b, ind, 3)
        ),
        "call" => {
            let callee = expr_or_none_ctx(&e.a, ind, 8);
            let typeargs = if e.args.is_empty() {
                String::new()
            } else {
                format!("[{}]", e.args.join(", "))
            };
            let parts: Vec<String> = e
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Expr(x) => Some(format_expr(x, ind, 0)),
                    _ => None,
                })
                .collect();
            format!("{}{}({})", callee, typeargs, parts.join(", "))
        }
        "lambda" => {
            let params: Vec<String> = e.params.iter().map(param_text).collect();
            format!("|{}| {}", params.join(", "), expr_or_none(&e.body, ind))
        }
        "match" => {
            let cases: Vec<MatchCase> = e
                .items
                .iter()
                .filter_map(|it| match it {
                    ExprItem::Case(c) => Some(c.clone()),
                    _ => None,
                })
                .collect();
            match_text(e.a.as_deref(), &cases, ind)
        }
        _ => "None".to_string(),
    }
}

fn expr_or_none_ctx(e: &Option<Box<Expr>>, ind: usize, ctx_prec: i32) -> String {
    match e {
        Some(x) => format_expr(x, ind, ctx_prec),
        None => "None".to_string(),
    }
}

fn param_text(p: &Param) -> String {
    let mut attrs = String::new();
    for a in &p.attrs {
        attrs.push_str(&format!("@{} ", a.name));
    }
    let own = if p.own == "~" {
        "~"
    } else if p.own == "own" {
        "own "
    } else {
        ""
    };
    let ty = match &p.ty {
        Some(t) => format!(": {}", format_type(Some(t))),
        None => String::new(),
    };
    format!("{}{}{}{}", attrs, own, p.name, ty)
}

fn pattern_text(pat: &Pattern) -> String {
    let head = match pat.kind.as_str() {
        "wild" => "_".to_string(),
        "str" => match &pat.value {
            ExprValue::Str(s) => str_lit(s),
            _ => "None".to_string(),
        },
        "bool" => match &pat.value {
            ExprValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            _ => "None".to_string(),
        },
        "none" => "None".to_string(),
        "float" => {
            let raw = pat.value.as_str().unwrap_or("");
            let v: f64 = raw.parse().unwrap_or(0.0);
            py_float_repr(v)
        }
        _ => match &pat.value {
            ExprValue::Int(i) => i.to_string(),
            ExprValue::Str(s) | ExprValue::Name(s) | ExprValue::Op(s) => s.clone(),
            ExprValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            ExprValue::Float(f) => py_float_repr(*f),
            ExprValue::None => "None".to_string(),
        },
    };
    if pat.args.is_empty() {
        head
    } else {
        let parts: Vec<String> = pat.args.iter().map(pattern_text).collect();
        format!("{}({})", head, parts.join(", "))
    }
}

fn match_text(subject: Option<&Expr>, cases: &[MatchCase], ind: usize) -> String {
    let pad = " ".repeat(ind);
    let head = format!(
        "match {}:",
        subject.map(|s| format_expr(s, ind, 0)).unwrap_or_else(|| "None".to_string())
    );
    let mut lines = vec![head];
    for case in cases {
        let cpad = " ".repeat(ind + 2);
        if case.is_block {
            lines.push(format!("{}{}:", cpad, pattern_text(&case.pattern)));
            if let CasePayload::Block(stmts) = &case.payload {
                lines.extend(format_stmts(stmts, ind + 4));
            }
        } else {
            let payload_text = match &case.payload {
                CasePayload::Expr(x) => format_expr(x, ind + 2, 0),
                CasePayload::Block(_) => "None".to_string(),
            };
            lines.push(format!(
                "{}{} -> {}",
                cpad,
                pattern_text(&case.pattern),
                payload_text
            ));
        }
    }
    let _ = pad;
    lines.join("\n")
}

pub fn format_stmts(stmts: &[Stmt], ind: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for st in stmts {
        lines.extend(stmt_lines(st, ind));
    }
    lines
}

fn stmt_lines(st: &Stmt, ind: usize) -> Vec<String> {
    let pad = " ".repeat(ind);
    match st.kind.as_str() {
        "let" => {
            let own = if st.own == "~" {
                "~"
            } else if st.own == "own" {
                "own "
            } else {
                ""
            };
            let ty = match &st.ty {
                Some(t) => format!(": {}", format_type(Some(t))),
                None => String::new(),
            };
            let kw = if st.is_mut { "mut" } else { "let" };
            vec![format!(
                "{}{} {}{}{} = {}",
                pad,
                kw,
                own,
                st.name,
                ty,
                expr_or_none(&st.expr, ind)
            )]
        }
        "ret" => match &st.expr {
            None => vec![format!("{}ret", pad)],
            Some(e) => vec![format!("{}ret {}", pad, format_expr(e, ind, 0))],
        },
        "expr" => vec![format!("{}{}", pad, expr_or_none(&st.expr, ind))],
        "assert" => vec![format!("{}assert {}", pad, expr_or_none(&st.expr, ind))],
        "inv" => vec![format!("{}inv {}", pad, expr_or_none(&st.expr, ind))],
        "assign" => vec![format!(
            "{}{} = {}",
            pad,
            expr_or_none(&st.target, ind),
            expr_or_none(&st.expr, ind)
        )],
        "if" => {
            let mut lines = vec![format!(
                "{}if {}:",
                pad,
                st.cond.as_ref().map(|c| format_expr(c, ind, 0)).unwrap_or_else(|| "None".into())
            )];
            lines.extend(format_stmts(&st.then, ind + 2));
            if !st.els.is_empty() {
                if st.els.len() == 1 && st.els[0].kind == "if" {
                    let sub = stmt_lines(&st.els[0], ind);
                    if let Some(first) = sub.first() {
                        lines.push(format!("{}else {}", pad, &first[ind..]));
                        lines.extend(sub.iter().skip(1).cloned());
                    }
                } else {
                    lines.push(format!("{}else:", pad));
                    lines.extend(format_stmts(&st.els, ind + 2));
                }
            }
            lines
        }
        "while" => {
            let mut lines = vec![format!(
                "{}while {}:",
                pad,
                st.cond.as_ref().map(|c| format_expr(c, ind, 0)).unwrap_or_else(|| "None".into())
            )];
            lines.extend(format_stmts(&st.then, ind + 2));
            lines
        }
        "for" => {
            let mut lines = vec![format!(
                "{}for {} in {}:",
                pad,
                st.var,
                expr_or_none(&st.expr, ind)
            )];
            lines.extend(format_stmts(&st.then, ind + 2));
            lines
        }
        "with" => {
            let mut lines = vec![format!(
                "{}with {}:",
                pad,
                expr_or_none(&st.expr, ind)
            )];
            lines.extend(format_stmts(&st.then, ind + 2));
            lines
        }
        "match" => vec![format!(
            "{}{}",
            pad,
            match_text(st.expr.as_deref(), &st.cases, ind)
        )],
        _ => vec![format!("{}# unsupported statement {}", pad, st.kind)],
    }
}

fn attr_text(a: &Attr) -> String {
    if !a.args.is_empty() {
        let parts: Vec<String> = a
            .args
            .iter()
            .map(|x| {
                if x.contains(' ') || x.contains('\n') {
                    str_lit(x)
                } else {
                    x.clone()
                }
            })
            .collect();
        format!("@{}({})", a.name, parts.join(", "))
    } else {
        format!("@{}", a.name)
    }
}

pub fn format_item(it: &Item) -> String {
    let mut lines: Vec<String> = Vec::new();
    for a in it.attrs() {
        lines.push(attr_text(a));
    }
    let pub_prefix = if it.is_pub() { "pub " } else { "" };
    match it {
        Item::Fn(f) => {
            if matches!(f.kind.as_str(), "test" | "prop" | "verify") {
                let params = if f.params.is_empty() {
                    String::new()
                } else {
                    let parts: Vec<String> = f.params.iter().map(param_text).collect();
                    format!("({})", parts.join(", "))
                };
                let title = if f.title.is_empty() { &f.name } else { &f.title };
                lines.push(format!(
                    "{}{} \"{}\"{}:",
                    pub_prefix, f.kind, title, params
                ));
                for r in &f.reqs {
                    lines.push(format!("  req {}", format_expr(r, 2, 0)));
                }
                for e in &f.enss {
                    lines.push(format!("  ens {}", format_expr(e, 2, 0)));
                }
                lines.extend(format_stmts(&f.body, 2));
                return lines.join("\n");
            }
            let generics = if f.generics.is_empty() {
                String::new()
            } else {
                let gs: Vec<String> = f
                    .generics
                    .iter()
                    .map(|(g, b)| if b.is_empty() { g.clone() } else { format!("{}: {}", g, b) })
                    .collect();
                format!("[{}]", gs.join(", "))
            };
            let parts: Vec<String> = f.params.iter().map(param_text).collect();
            let params = format!("({})", parts.join(", "));
            let ret = match &f.ret {
                Some(r) => format!(" -> {}", format_type(Some(r))),
                None => String::new(),
            };
            let eff = if f.effects.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> = f
                    .effects
                    .iter()
                    .map(|e| {
                        if e == "Err" {
                            if let Some(et) = &f.err_ty {
                                return format!("Err({})", format_type(Some(et)));
                            }
                        }
                        e.clone()
                    })
                    .collect();
                format!(" !{}", parts.join(","))
            };
            if f.is_extern {
                lines.push(format!(
                    "{}extern fn {}{}{}{}{}",
                    pub_prefix, f.name, generics, params, ret, eff
                ));
                return lines.join("\n");
            }
            let async_prefix = if f.is_async { "async " } else { "" };
            lines.push(format!(
                "{}{}fn {}{}{}{}{}:",
                pub_prefix, async_prefix, f.name, generics, params, ret, eff
            ));
            for r in &f.reqs {
                lines.push(format!("  req {}", format_expr(r, 2, 0)));
            }
            for e in &f.enss {
                lines.push(format!("  ens {}", format_expr(e, 2, 0)));
            }
            lines.extend(format_stmts(&f.body, 2));
            lines.join("\n")
        }
        Item::Type(t) => {
            if t.kind == "struct" {
                lines.push(format!("{}type {}:", pub_prefix, t.name));
                for (fname, fty) in &t.fields {
                    lines.push(format!("  {}: {}", fname, format_type(Some(fty))));
                }
            } else {
                let where_text = match &t.where_ {
                    Some(w) => format!(" where {}", format_expr(w, 0, 0)),
                    None => String::new(),
                };
                lines.push(format!(
                    "{}type {}: {}{}",
                    pub_prefix,
                    t.name,
                    format_type(t.base.as_ref()),
                    where_text
                ));
            }
            lines.join("\n")
        }
        Item::Enum(e) => {
            lines.push(format!("{}enum {}:", pub_prefix, e.name));
            for v in &e.variants {
                lines.push(format!("  {}", v));
            }
            lines.join("\n")
        }
    }
}

pub fn format_file(f: &FileAst) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (path, tree, _sp) in &f.imports {
        if !tree.is_empty() {
            parts.push(format!("use {}/{{{}}}", path, tree.join(", ")));
        } else {
            parts.push(format!("use {}", path));
        }
    }
    let body: Vec<String> = f.items.iter().map(format_item).collect();
    let mut out = String::new();
    if !parts.is_empty() {
        out.push_str(&parts.join("\n"));
        out.push('\n');
        if !body.is_empty() {
            out.push('\n');
        }
    }
    out.push_str(&body.join("\n\n"));
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub fn format_source(src: &str, module: &str) -> Result<String, SourceError> {
    let mut prefix = String::new();
    let mut body = src;
    if let Some(rest) = src.strip_prefix("#!") {
        let _ = rest;
        match src.find('\n') {
            None => {
                return Ok(if src.ends_with('\n') {
                    src.to_string()
                } else {
                    format!("{}\n", src)
                })
            }
            Some(nl) => {
                prefix = src[..nl + 1].to_string();
                body = &src[nl + 1..];
            }
        }
    }
    let f = parse_source(body, module, "")?;
    Ok(format!("{}{}", prefix, format_file(&f)))
}
