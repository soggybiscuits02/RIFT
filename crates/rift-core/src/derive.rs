//! `@derive(...)` lowering (transcription of `derive.py`):
//! deterministic AST-to-AST desugaring. `prepare_program` calls
//! `expand_derives` before signatures are registered, so generated
//! functions flow through the ordinary Tier-0 checker. Anything
//! unsupported is an E180 diagnostic, never a silent no-op.
//!
//! Python marks generated fns with a `_derived` attribute for
//! idempotency; here that lives in a side table keyed by fn name.

use crate::ast::*;
use crate::span::Span;
use std::collections::HashMap;

pub const SUPPORTED_TRAITS: [&str; 4] = ["Eq", "Hash", "Json", "Cli"];

const INT_TYPES: [&str; 9] = ["u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "int"];
const FLOAT_TYPES: [&str; 3] = ["f32", "f64", "float"];

#[derive(Debug, Clone, PartialEq)]
pub struct DeriveError {
    pub code: String,
    pub sym: String,
    pub span: Span,
    pub msg: String,
    pub have: String,
    pub need: String,
}

// ------------------------------------------------------------------ AST utils
fn ex(kind: &str, span: Span, value: ExprValue) -> Expr {
    Expr::new(kind, span, value)
}
fn var_e(name: &str, span: Span) -> Expr {
    ex("var", span, ExprValue::Name(name.to_string()))
}
fn field_e(obj: Expr, name: &str, span: Span) -> Expr {
    Expr {
        kind: "field".to_string(),
        span,
        value: ExprValue::Name(name.to_string()),
        a: Some(Box::new(obj)),
        ..Default::default()
    }
}
fn call_e(callee: Expr, args: Vec<Expr>, span: Span, typeargs: Vec<String>) -> Expr {
    Expr {
        kind: "call".to_string(),
        span,
        value: ExprValue::None,
        args: typeargs,
        a: Some(Box::new(callee)),
        items: args.into_iter().map(ExprItem::Expr).collect(),
        ..Default::default()
    }
}
fn dotted_e(name: &str, args: Vec<Expr>, span: Span, typeargs: Vec<String>) -> Expr {
    let mut parts = name.split('.');
    let mut expr = var_e(parts.next().unwrap_or(""), span);
    for part in parts {
        expr = field_e(expr, part, span);
    }
    call_e(expr, args, span, typeargs)
}
fn binop_e(op: &str, a: Expr, b: Expr, span: Span) -> Expr {
    Expr {
        kind: "binop".to_string(),
        span,
        value: ExprValue::Op(op.to_string()),
        a: Some(Box::new(a)),
        b: Some(Box::new(b)),
        ..Default::default()
    }
}
fn str_e(text: &str, span: Span) -> Expr {
    ex("str", span, ExprValue::Str(text.to_string()))
}
fn int_e(v: i128, span: Span) -> Expr {
    ex("int", span, ExprValue::Int(v))
}
fn float_e(v: f64, span: Span) -> Expr {
    ex("float", span, ExprValue::Float(v))
}
fn bool_e(v: bool, span: Span) -> Expr {
    ex("bool", span, ExprValue::Bool(v))
}
fn none_e(span: Span) -> Expr {
    ex("none", span, ExprValue::None)
}
fn ret_s(expr: Expr, span: Span) -> Stmt {
    Stmt {
        kind: "ret".to_string(),
        span,
        expr: Some(Box::new(expr)),
        ..Default::default()
    }
}
fn let_s(name: &str, ty: Option<TyRef>, expr: Expr, span: Span, is_mut: bool) -> Stmt {
    Stmt {
        kind: "let".to_string(),
        span,
        name: name.to_string(),
        ty,
        expr: Some(Box::new(expr)),
        is_mut,
        ..Default::default()
    }
}
fn assign_s(name: &str, expr: Expr, span: Span) -> Stmt {
    Stmt {
        kind: "assign".to_string(),
        span,
        target: Some(Box::new(var_e(name, span))),
        expr: Some(Box::new(expr)),
        ..Default::default()
    }
}
fn expr_stmt(e: Expr, span: Span) -> Stmt {
    Stmt {
        kind: "expr".to_string(),
        span,
        expr: Some(Box::new(e)),
        ..Default::default()
    }
}
fn if_s(cond: Expr, then: Vec<Stmt>, els: Vec<Stmt>, span: Span) -> Stmt {
    Stmt {
        kind: "if".to_string(),
        span,
        cond: Some(Box::new(cond)),
        then,
        els,
        ..Default::default()
    }
}
fn ty_e(name: &str, span: Span, args: Vec<TyArg>, opt: bool) -> TyRef {
    TyRef {
        name: name.to_string(),
        args,
        own: String::new(),
        opt,
        span,
    }
}
fn copy_ty(ty: &TyRef) -> TyRef {
    let mut out = ty.clone();
    out.own = String::new();
    out
}
fn unopt(ty: &TyRef) -> TyRef {
    let mut out = copy_ty(ty);
    out.opt = false;
    out
}
fn type_spec(ty: &TyRef) -> String {
    let base = unopt(ty);
    if base.name == "list" {
        if let Some(TyArg::Ref(inner)) = base.args.first() {
            return format!("[{}]", type_spec(inner));
        }
    }
    if base.name == "enum" {
        return "enum".to_string();
    }
    base.name.clone()
}
fn param_e(name: &str, ty: TyRef, span: Span) -> Param {
    Param {
        name: name.to_string(),
        ty: Some(ty),
        own: String::new(),
        attrs: Vec::new(),
        span,
    }
}
fn fndef_e(
    name: &str,
    pub_: bool,
    params: Vec<Param>,
    ret: TyRef,
    body: Vec<Stmt>,
    span: Span,
) -> FnDef {
    FnDef {
        name: name.to_string(),
        pub_,
        params,
        generics: Vec::new(),
        ret: Some(ret),
        effects: Vec::new(),
        err_ty: None,
        effect_span_end: 0,
        reqs: Vec::new(),
        enss: Vec::new(),
        body,
        attrs: Vec::new(),
        span,
        kind: "fn".to_string(),
        title: String::new(),
        is_async: false,
        is_extern: false,
    }
}

// ------------------------------------------------------------------ registries
#[derive(Default)]
struct Registry {
    structs: HashMap<String, TypeDef>,
    enums: HashMap<String, EnumDef>,
    aliases: HashMap<String, TypeDef>,
}

impl Registry {
    fn new(files: &[(String, FileAst)]) -> Self {
        let mut reg = Registry::default();
        for (_m, f) in files {
            for it in &f.items {
                match it {
                    Item::Type(t) if t.kind == "struct" => {
                        reg.structs.insert(t.name.clone(), t.clone());
                    }
                    Item::Type(t) if t.kind == "alias" => {
                        reg.aliases.insert(t.name.clone(), t.clone());
                    }
                    Item::Enum(e) => {
                        reg.enums.insert(e.name.clone(), e.clone());
                    }
                    _ => {}
                }
            }
        }
        reg
    }

    fn enum_variants(&self, ty: &TyRef) -> Vec<String> {
        if ty.name == "enum" {
            return ty
                .args
                .iter()
                .filter_map(|a| match a {
                    TyArg::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
        }
        match self.enums.get(&ty.name) {
            Some(d) => d.variants.clone(),
            None => Vec::new(),
        }
    }

    fn is_enum(&self, ty: &TyRef) -> bool {
        ty.name == "enum" || self.enums.contains_key(&ty.name)
    }

    fn cli_supported(&self, ty: &TyRef, depth: i32) -> bool {
        if depth > 16 {
            return false;
        }
        if ty.opt {
            return self.cli_supported(&unopt(ty), depth + 1);
        }
        let is_prim = INT_TYPES.contains(&ty.name.as_str())
            || FLOAT_TYPES.contains(&ty.name.as_str())
            || matches!(ty.name.as_str(), "bool" | "str" | "bytes" | "void");
        if is_prim {
            return ty.name != "void";
        }
        if ty.name == "list" {
            return match ty.args.first() {
                Some(TyArg::Ref(inner)) => self.cli_supported(inner, depth + 1),
                _ => false,
            };
        }
        if self.is_enum(ty) {
            return !self.enum_variants(ty).is_empty();
        }
        if self.structs.contains_key(&ty.name) {
            return true; // carried as one JSON token
        }
        if let Some(alias) = self.aliases.get(&ty.name) {
            if let Some(base) = &alias.base {
                return self.cli_supported(base, depth + 1);
            }
        }
        false
    }
}

// ------------------------------------------------------------------ generators
fn gen_eq(td: &TypeDef) -> FnDef {
    let span = td.span;
    let mut expr = if td.kind == "enum" {
        binop_e("==", var_e("a", span), var_e("b", span), span)
    } else {
        bool_e(true, span)
    };
    for (fname, _) in &td.fields {
        let cmp_ = binop_e(
            "==",
            field_e(var_e("a", span), fname, span),
            field_e(var_e("b", span), fname, span),
            span,
        );
        expr = if expr.kind == "bool" {
            cmp_
        } else {
            binop_e("and", expr, cmp_, span)
        };
    }
    let params = vec![
        param_e("a", ty_e(&td.name, span, vec![], false), span),
        param_e("b", ty_e(&td.name, span, vec![], false), span),
    ];
    fndef_e(
        &format!("{}__eq", td.name),
        td.pub_,
        params,
        ty_e("bool", span, vec![], false),
        vec![ret_s(expr, span)],
        span,
    )
}

fn gen_hash(td: &TypeDef) -> FnDef {
    let span = td.span;
    let params = vec![param_e("a", ty_e(&td.name, span, vec![], false), span)];
    let body = vec![ret_s(
        call_e(var_e("hash", span), vec![var_e("a", span)], span, vec![]),
        span,
    )];
    fndef_e(
        &format!("{}__hash", td.name),
        td.pub_,
        params,
        ty_e("u64", span, vec![], false),
        body,
        span,
    )
}

fn gen_to_json(td: &TypeDef) -> FnDef {
    let span = td.span;
    let params = vec![param_e("a", ty_e(&td.name, span, vec![], false), span)];
    let body = vec![ret_s(
        dotted_e("json.encode", vec![var_e("a", span)], span, vec![]),
        span,
    )];
    fndef_e(
        &format!("{}__to_json", td.name),
        td.pub_,
        params,
        ty_e("str", span, vec![], false),
        body,
        span,
    )
}

fn gen_from_json(td: &TypeDef) -> FnDef {
    let span = td.span;
    let params = vec![param_e("s", ty_e("str", span, vec![], false), span)];
    let decode = dotted_e(
        "json.decode",
        vec![var_e("s", span)],
        span,
        vec![td.name.clone()],
    );
    let opt_expr = Expr {
        kind: "opt".to_string(),
        span,
        value: ExprValue::Op("?".to_string()),
        a: Some(Box::new(decode)),
        ..Default::default()
    };
    fndef_e(
        &format!("{}__from_json", td.name),
        td.pub_,
        params,
        ty_e(&td.name, span, vec![], true),
        vec![ret_s(opt_expr, span)],
        span,
    )
}

fn cli_default(reg: &Registry, ty: &TyRef, span: Span) -> Expr {
    if ty.opt {
        return none_e(span);
    }
    if let Some(alias) = reg.aliases.get(&ty.name) {
        if let Some(base) = &alias.base {
            return cli_default(reg, base, span);
        }
    }
    if INT_TYPES.contains(&ty.name.as_str()) {
        return int_e(0, span);
    }
    if FLOAT_TYPES.contains(&ty.name.as_str()) {
        return float_e(0.0, span);
    }
    if ty.name == "bool" {
        return bool_e(false, span);
    }
    if ty.name == "str" || ty.name == "bytes" {
        return str_e("", span);
    }
    if ty.name == "list" {
        return Expr {
            kind: "list".to_string(),
            span,
            value: ExprValue::None,
            ..Default::default()
        };
    }
    if reg.is_enum(ty) {
        let variants = reg.enum_variants(ty);
        return match variants.first() {
            Some(v) => var_e(v, span),
            None => none_e(span),
        };
    }
    if reg.structs.contains_key(&ty.name) {
        let decode = dotted_e("json.decode", vec![str_e("{}", span)], span, vec![ty.name.clone()]);
        return Expr {
            kind: "force".to_string(),
            span,
            value: ExprValue::Op("!".to_string()),
            a: Some(Box::new(decode)),
            ..Default::default()
        };
    }
    none_e(span)
}

fn cli_assign_enum_chain(
    variants: &[String],
    idx: usize,
    local: &str,
    tok: &str,
    span: Span,
) -> Vec<Stmt> {
    if idx >= variants.len() {
        return vec![ret_s(none_e(span), span)];
    }
    let v = &variants[idx];
    vec![if_s(
        binop_e("==", var_e(tok, span), str_e(v, span), span),
        vec![assign_s(local, var_e(v, span), span)],
        cli_assign_enum_chain(variants, idx + 1, local, tok, span),
        span,
    )]
}

fn cli_assign(reg: &Registry, local: &str, ty: &TyRef, tok: &str, span: Span) -> Vec<Stmt> {
    if ty.opt {
        let inner = unopt(ty);
        return vec![if_s(
            binop_e("==", var_e(tok, span), str_e("null", span), span),
            vec![assign_s(local, none_e(span), span)],
            cli_assign(reg, local, &inner, tok, span),
            span,
        )];
    }
    if let Some(alias) = reg.aliases.get(&ty.name) {
        if let Some(base) = &alias.base {
            let b = base.clone();
            return cli_assign(reg, local, &b, tok, span);
        }
    }
    if ty.name == "bool" {
        return vec![
            if_s(
                binop_e("!=", var_e(tok, span), str_e("true", span), span),
                vec![if_s(
                    binop_e("!=", var_e(tok, span), str_e("false", span), span),
                    vec![ret_s(none_e(span), span)],
                    vec![],
                    span,
                )],
                vec![],
                span,
            ),
            assign_s(
                local,
                binop_e("==", var_e(tok, span), str_e("true", span), span),
                span,
            ),
        ];
    }
    if reg.is_enum(ty) {
        let variants = reg.enum_variants(ty);
        return cli_assign_enum_chain(&variants, 0, local, tok, span);
    }
    if ty.name == "str" || ty.name == "bytes" {
        return vec![assign_s(local, var_e(tok, span), span)];
    }
    if INT_TYPES.contains(&ty.name.as_str()) || FLOAT_TYPES.contains(&ty.name.as_str()) {
        let decode = dotted_e("json.decode", vec![var_e(tok, span)], span, vec![ty.name.clone()]);
        let opt_expr = Expr {
            kind: "opt".to_string(),
            span,
            value: ExprValue::Op("?".to_string()),
            a: Some(Box::new(decode)),
            ..Default::default()
        };
        return vec![assign_s(local, opt_expr, span)];
    }
    if ty.name == "list" || reg.structs.contains_key(&ty.name) {
        let decode = dotted_e(
            "json.decode",
            vec![var_e(tok, span)],
            span,
            vec![type_spec(ty)],
        );
        let opt_expr = Expr {
            kind: "opt".to_string(),
            span,
            value: ExprValue::Op("?".to_string()),
            a: Some(Box::new(decode)),
            ..Default::default()
        };
        return vec![assign_s(local, opt_expr, span)];
    }
    vec![ret_s(none_e(span), span)]
}

fn cli_token_expr(reg: &Registry, ty: &TyRef, expr: Expr, span: Span) -> Expr {
    if ty.opt {
        return dotted_e("json.encode", vec![expr], span, vec![]);
    }
    if let Some(alias) = reg.aliases.get(&ty.name) {
        if let Some(base) = &alias.base {
            let b = base.clone();
            return cli_token_expr(reg, &b, expr, span);
        }
    }
    let is_prim = INT_TYPES.contains(&ty.name.as_str())
        || FLOAT_TYPES.contains(&ty.name.as_str())
        || matches!(ty.name.as_str(), "bool" | "str" | "bytes" | "void");
    if is_prim || reg.is_enum(ty) {
        return call_e(var_e("str", span), vec![expr], span, vec![]);
    }
    dotted_e("json.encode", vec![expr], span, vec![])
}

fn push_stmt(text: Expr, span: Span) -> Stmt {
    expr_stmt(
        call_e(
            field_e(var_e("__cli_out", span), "push", span),
            vec![text],
            span,
            vec![],
        ),
        span,
    )
}

fn gen_to_cli(reg: &Registry, td: &TypeDef) -> FnDef {
    let span = td.span;
    let params = vec![param_e("a", ty_e(&td.name, span, vec![], false), span)];
    let list_str_ty = ty_e(
        "list",
        span,
        vec![TyArg::Ref(Box::new(ty_e("str", span, vec![], false)))],
        false,
    );
    let mut body: Vec<Stmt> = vec![let_s(
        "__cli_out",
        Some(list_str_ty.clone()),
        Expr {
            kind: "list".to_string(),
            span,
            value: ExprValue::None,
            ..Default::default()
        },
        span,
        true,
    )];
    for (fname, fty) in &td.fields {
        let flag = format!("--{}", fname);
        body.push(push_stmt(str_e(&flag, span), span));
        let fexpr = field_e(var_e("a", span), fname, span);
        if fty.opt {
            let inner_tok = cli_token_expr(reg, &unopt(fty), fexpr.clone(), span);
            body.push(if_s(
                binop_e("==", fexpr, none_e(span), span),
                vec![push_stmt(str_e("null", span), span)],
                vec![push_stmt(inner_tok, span)],
                span,
            ));
        } else {
            body.push(push_stmt(cli_token_expr(reg, fty, fexpr, span), span));
        }
    }
    body.push(ret_s(var_e("__cli_out", span), span));
    fndef_e(
        &format!("{}__to_cli", td.name),
        td.pub_,
        params,
        list_str_ty,
        body,
        span,
    )
}

fn cli_field_chain(
    reg: &Registry,
    fields: &[(String, TyRef)],
    idx: usize,
    pending: &str,
    tok: &str,
    span: Span,
) -> Vec<Stmt> {
    if idx >= fields.len() {
        return vec![ret_s(none_e(span), span)];
    }
    let (fname, fty) = &fields[idx];
    let flag = format!("--{}", fname);
    let local = format!("__cli_{}", fname);
    let mut then = cli_assign(reg, &local, fty, tok, span);
    then.push(assign_s(&format!("__cli_seen_{}", fname), bool_e(true, span), span));
    then.push(assign_s(pending, str_e("", span), span));
    vec![if_s(
        binop_e("==", var_e(pending, span), str_e(&flag, span), span),
        then,
        cli_field_chain(reg, fields, idx + 1, pending, tok, span),
        span,
    )]
}

fn cli_flag_chain(
    fields: &[(String, TyRef)],
    branches: &[(String, String)],
    idx: usize,
    pending: &str,
    tok: &str,
    span: Span,
) -> Vec<Stmt> {
    let _ = fields;
    if idx >= branches.len() {
        return vec![ret_s(none_e(span), span)];
    }
    let flag = &branches[idx].0;
    vec![if_s(
        binop_e("==", var_e(tok, span), str_e(flag, span), span),
        vec![assign_s(pending, str_e(flag, span), span)],
        cli_flag_chain(fields, branches, idx + 1, pending, tok, span),
        span,
    )]
}

fn gen_from_cli(reg: &Registry, td: &TypeDef) -> FnDef {
    let span = td.span;
    let pending = "__cli_pending";
    let tok = "__cli_tok";
    let mut body: Vec<Stmt> = vec![let_s(
        pending,
        Some(ty_e("str", span, vec![], false)),
        str_e("", span),
        span,
        true,
    )];
    for (fname, fty) in &td.fields {
        body.push(let_s(
            &format!("__cli_{}", fname),
            None,
            cli_default(reg, fty, span),
            span,
            true,
        ));
        body.push(let_s(
            &format!("__cli_seen_{}", fname),
            Some(ty_e("bool", span, vec![], false)),
            bool_e(false, span),
            span,
            true,
        ));
    }
    let branches: Vec<(String, String)> = td
        .fields
        .iter()
        .map(|(fname, _)| {
            let flag = format!("--{}", fname);
            (flag.clone(), flag)
        })
        .collect();
    let loop_body = vec![if_s(
        binop_e("!=", var_e(pending, span), str_e("", span), span),
        cli_field_chain(reg, &td.fields, 0, pending, tok, span),
        cli_flag_chain(&td.fields, &branches, 0, pending, tok, span),
        span,
    )];
    body.push(Stmt {
        kind: "for".to_string(),
        span,
        var: tok.to_string(),
        expr: Some(Box::new(var_e("args", span))),
        then: loop_body,
        ..Default::default()
    });
    body.push(if_s(
        binop_e("!=", var_e(pending, span), str_e("", span), span),
        vec![ret_s(none_e(span), span)],
        vec![],
        span,
    ));
    for (fname, _) in &td.fields {
        body.push(if_s(
            Expr {
                kind: "unop".to_string(),
                span,
                value: ExprValue::Op("!".to_string()),
                a: Some(Box::new(var_e(&format!("__cli_seen_{}", fname), span))),
                ..Default::default()
            },
            vec![ret_s(none_e(span), span)],
            vec![],
            span,
        ));
    }
    let ctor = call_e(
        var_e(&td.name, span),
        td.fields
            .iter()
            .map(|(fname, _)| var_e(&format!("__cli_{}", fname), span))
            .collect(),
        span,
        vec![],
    );
    body.push(ret_s(ctor, span));
    let list_str_ty = ty_e(
        "list",
        span,
        vec![TyArg::Ref(Box::new(ty_e("str", span, vec![], false)))],
        false,
    );
    let params = vec![param_e("args", list_str_ty, span)];
    fndef_e(
        &format!("{}__from_cli", td.name),
        td.pub_,
        params,
        ty_e(&td.name, span, vec![], true),
        body,
        span,
    )
}

fn generated_for(reg: &Registry, td: &TypeDef, trait_: &str) -> Vec<FnDef> {
    match trait_ {
        "Eq" => vec![gen_eq(td)],
        "Hash" => vec![gen_hash(td)],
        "Json" => vec![gen_to_json(td), gen_from_json(td)],
        "Cli" => vec![gen_to_cli(reg, td), gen_from_cli(reg, td)],
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------------ expansion
pub fn expand_derives(files: &mut [(String, FileAst)]) -> Vec<DeriveError> {
    let mut errors: Vec<DeriveError> = Vec::new();
    let reg = Registry::new(files);
    // first FnDef by name (files order) -> its _derived marker, if any
    let mut existing: HashMap<String, Option<(String, String)>> = HashMap::new();
    for (_m, f) in files.iter() {
        for it in &f.items {
            if let Item::Fn(fd) = it {
                existing.entry(fd.name.clone()).or_insert(None);
            }
        }
    }
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&a, &b| files[a].0.cmp(&files[b].0));

    for &fi in &order {
        let mod_name = files[fi].0.clone();
        let snapshot: Vec<Item> = files[fi].1.items.clone();
        let mut generated: Vec<FnDef> = Vec::new();
        for it in &snapshot {
            let derive_attrs: Vec<Attr> = it
                .attrs()
                .iter()
                .filter(|a| a.name == "derive")
                .cloned()
                .collect();
            if derive_attrs.is_empty() {
                continue;
            }
            let sym = format!("{}::{}", mod_name, it.name());
            let attr = derive_attrs[0].clone();
            let mut traits: Vec<&'static str> = Vec::new();
            let mut bad: Vec<String> = Vec::new();
            for a in &derive_attrs {
                for raw in &a.args {
                    let canon = match raw.to_lowercase().as_str() {
                        "eq" => Some("Eq"),
                        "hash" => Some("Hash"),
                        "json" => Some("Json"),
                        "cli" => Some("Cli"),
                        _ => None,
                    };
                    match canon {
                        None => bad.push(raw.clone()),
                        Some(c) => {
                            if !traits.contains(&c) {
                                traits.push(c);
                            }
                        }
                    }
                }
            }
            for raw in &bad {
                errors.push(DeriveError {
                    code: "E180".to_string(),
                    sym: sym.clone(),
                    span: attr.span,
                    msg: format!("unsupported @derive({})", raw),
                    have: raw.clone(),
                    need: "Eq, Hash, Json, Cli".to_string(),
                });
            }
            let td = match it {
                Item::Type(t) if t.kind == "struct" => t.clone(),
                Item::Enum(e) => TypeDef {
                    name: e.name.clone(),
                    pub_: e.pub_,
                    kind: "enum".to_string(),
                    fields: Vec::new(),
                    base: None,
                    where_: None,
                    attrs: e.attrs.clone(),
                    span: e.span,
                },
                _ => {
                    errors.push(DeriveError {
                        code: "E180".to_string(),
                        sym: sym.clone(),
                        span: attr.span,
                        msg: "@derive is only supported on struct and enum types".to_string(),
                        have: it.type_name().to_string(),
                        need: "struct or enum type".to_string(),
                    });
                    continue;
                }
            };
            for trait_ in &traits {
                if *trait_ == "Cli" && td.kind == "enum" {
                    errors.push(DeriveError {
                        code: "E180".to_string(),
                        sym: sym.clone(),
                        span: attr.span,
                        msg: "@derive(Cli) is not supported on enum types".to_string(),
                        have: "Cli on enum".to_string(),
                        need: "Eq, Hash, Json on enums".to_string(),
                    });
                    continue;
                }
                if *trait_ == "Cli" {
                    let bad_fields: Vec<String> = td
                        .fields
                        .iter()
                        .filter(|(_fn, ft)| !reg.cli_supported(ft, 0))
                        .map(|(fn_, _)| fn_.clone())
                        .collect();
                    if !bad_fields.is_empty() {
                        errors.push(DeriveError {
                            code: "E180".to_string(),
                            sym: sym.clone(),
                            span: attr.span,
                            msg: format!(
                                "@derive(Cli) cannot encode field(s): {}",
                                bad_fields.join(", ")
                            ),
                            have: bad_fields.join(", "),
                            need: "str/int/float/bool/enum/list/struct/opt fields".to_string(),
                        });
                        continue;
                    }
                }
                if *trait_ == "Hash" {
                    let bad_fields: Vec<String> = td
                        .fields
                        .iter()
                        .filter(|(_fn, ft)| ft.name == "void")
                        .map(|(fn_, _)| fn_.clone())
                        .collect();
                    if !bad_fields.is_empty() {
                        errors.push(DeriveError {
                            code: "E180".to_string(),
                            sym: sym.clone(),
                            span: attr.span,
                            msg: format!(
                                "@derive(Hash) cannot hash field(s): {}",
                                bad_fields.join(", ")
                            ),
                            have: bad_fields.join(", "),
                            need: "hashable fields".to_string(),
                        });
                        continue;
                    }
                }
                let fns = generated_for(&reg, &td, trait_);
                let mut skip = false;
                for gen in &fns {
                    if let Some(marker) = existing.get(&gen.name) {
                        if let Some((tn, tr)) = marker {
                            if tn == &td.name && tr == trait_ {
                                continue; // already expanded (idempotent)
                            }
                        }
                        errors.push(DeriveError {
                            code: "E180".to_string(),
                            sym: sym.clone(),
                            span: attr.span,
                            msg: format!(
                                "@derive({}) generates '{}' but it is already defined",
                                trait_, gen.name
                            ),
                            have: gen.name.clone(),
                            need: "rename the existing function".to_string(),
                        });
                        skip = true;
                        break;
                    }
                }
                if skip {
                    continue;
                }
                for gen in fns {
                    if existing.contains_key(&gen.name) {
                        continue;
                    }
                    existing.insert(
                        gen.name.clone(),
                        Some((td.name.clone(), trait_.to_string())),
                    );
                    generated.push(gen);
                }
            }
        }
        for gen in generated {
            files[fi].1.items.push(Item::Fn(gen));
        }
    }
    errors
}
