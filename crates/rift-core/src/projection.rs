//! AST -> tagged-JSON projection (docs/rust-port.md §3.2/§3.8.3) — mirror
//! of `ast_projection.py` for shadow-diffing against Python.
//! Compared structurally, never textually; never hashed.
//!
//! Quirk preserved from Python: `_proj` seeds `{"kind": <type name>}`
//! then overwrites it with the node's own `kind` *field* when the
//! dataclass has one (Expr/Stmt/Pattern/FnDef/TypeDef). EnumDef,
//! TyRef, Param, Attr and AttrArg keep their type name.

use crate::ast::*;
use crate::json::Json;
use crate::span::Span;

fn jstr(s: &str) -> Json {
    Json::Str(s.to_string())
}

fn span_json(span: Span) -> Json {
    Json::Array(
        span.to_array()
            .iter()
            .map(|v| Json::Int(*v as i128))
            .collect(),
    )
}

fn value_json(v: &ExprValue) -> Json {
    match v {
        ExprValue::None => Json::Null,
        ExprValue::Int(i) => Json::Int(*i),
        ExprValue::Float(f) => Json::Float(*f),
        ExprValue::Str(s) | ExprValue::Name(s) | ExprValue::Op(s) => Json::Str(s.clone()),
        ExprValue::Bool(b) => Json::Bool(*b),
    }
}

fn obj(pairs: Vec<(String, Json)>) -> Json {
    Json::Object(pairs)
}

pub fn tyref_json(t: &TyRef) -> Json {
    obj(vec![
        ("kind".into(), jstr("TyRef")),
        ("name".into(), jstr(&t.name)),
        (
            "args".into(),
            Json::Array(t.args.iter().map(tyarg_json).collect()),
        ),
        ("own".into(), jstr(&t.own)),
        ("opt".into(), Json::Bool(t.opt)),
        ("span".into(), span_json(t.span)),
    ])
}

fn tyarg_json(a: &TyArg) -> Json {
    match a {
        TyArg::Ref(r) => tyref_json(r),
        TyArg::Int(i) => Json::Int(*i),
        TyArg::Text(s) => Json::Str(s.clone()),
        TyArg::Attr(a) => obj(vec![
            ("kind".into(), jstr("AttrArg")),
            ("name".into(), jstr(&a.name)),
            ("text".into(), jstr(&a.text)),
        ]),
    }
}

pub fn attr_json(a: &Attr) -> Json {
    obj(vec![
        ("kind".into(), jstr("Attr")),
        ("name".into(), jstr(&a.name)),
        (
            "args".into(),
            Json::Array(a.args.iter().map(|x| Json::Str(x.clone())).collect()),
        ),
        ("span".into(), span_json(a.span)),
    ])
}

fn attrs_json(attrs: &[Attr]) -> Json {
    Json::Array(attrs.iter().map(attr_json).collect())
}

pub fn param_json(p: &Param) -> Json {
    obj(vec![
        ("kind".into(), jstr("Param")),
        ("name".into(), jstr(&p.name)),
        (
            "ty".into(),
            p.ty.as_ref().map(tyref_json).unwrap_or(Json::Null),
        ),
        ("own".into(), jstr(&p.own)),
        ("attrs".into(), attrs_json(&p.attrs)),
        ("span".into(), span_json(p.span)),
    ])
}

pub fn pattern_json(p: &Pattern) -> Json {
    obj(vec![
        ("kind".into(), jstr(&p.kind)),
        ("value".into(), value_json(&p.value)),
        ("span".into(), span_json(p.span)),
        (
            "args".into(),
            Json::Array(p.args.iter().map(pattern_json).collect()),
        ),
    ])
}

fn case_json(c: &MatchCase) -> Json {
    let payload = match &c.payload {
        CasePayload::Expr(e) => expr_json(e),
        CasePayload::Block(stmts) => Json::Array(stmts.iter().map(stmt_json).collect()),
    };
    Json::Array(vec![pattern_json(&c.pattern), payload, Json::Bool(c.is_block)])
}

pub fn expr_json(e: &Expr) -> Json {
    let items: Vec<Json> = e
        .items
        .iter()
        .map(|it| match it {
            ExprItem::Expr(x) => expr_json(x),
            ExprItem::Pair(a, b) => Json::Array(vec![expr_json(a), expr_json(b)]),
            ExprItem::Case(c) => case_json(c),
        })
        .collect();
    obj(vec![
        ("kind".into(), jstr(&e.kind)),
        ("span".into(), span_json(e.span)),
        ("value".into(), value_json(&e.value)),
        (
            "args".into(),
            Json::Array(e.args.iter().map(|x| Json::Str(x.clone())).collect()),
        ),
        ("a".into(), e.a.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null)),
        ("b".into(), e.b.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null)),
        ("items".into(), Json::Array(items)),
        (
            "params".into(),
            Json::Array(e.params.iter().map(param_json).collect()),
        ),
        (
            "body".into(),
            e.body.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null),
        ),
    ])
}

pub fn stmt_json(s: &Stmt) -> Json {
    obj(vec![
        ("kind".into(), jstr(&s.kind)),
        ("span".into(), span_json(s.span)),
        ("name".into(), jstr(&s.name)),
        ("own".into(), jstr(&s.own)),
        ("ty".into(), s.ty.as_ref().map(tyref_json).unwrap_or(Json::Null)),
        (
            "expr".into(),
            s.expr.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null),
        ),
        (
            "cond".into(),
            s.cond.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null),
        ),
        (
            "then".into(),
            Json::Array(s.then.iter().map(stmt_json).collect()),
        ),
        (
            "els".into(),
            Json::Array(s.els.iter().map(stmt_json).collect()),
        ),
        ("var".into(), jstr(&s.var)),
        (
            "target".into(),
            s.target.as_ref().map(|x| expr_json(x)).unwrap_or(Json::Null),
        ),
        (
            "cases".into(),
            Json::Array(s.cases.iter().map(case_json).collect()),
        ),
        ("mock_eff".into(), jstr(&s.mock_eff)),
        ("mut".into(), Json::Bool(s.is_mut)),
    ])
}

pub fn item_json(it: &Item) -> Json {
    match it {
        Item::Fn(f) => obj(vec![
            ("kind".into(), jstr(&f.kind)),
            ("name".into(), jstr(&f.name)),
            ("pub".into(), Json::Bool(f.pub_)),
            (
                "params".into(),
                Json::Array(f.params.iter().map(param_json).collect()),
            ),
            (
                "generics".into(),
                Json::Array(
                    f.generics
                        .iter()
                        .map(|(g, b)| Json::Array(vec![jstr(g), jstr(b)]))
                        .collect(),
                ),
            ),
            (
                "ret".into(),
                f.ret.as_ref().map(tyref_json).unwrap_or(Json::Null),
            ),
            (
                "effects".into(),
                Json::Array(f.effects.iter().map(|x| Json::Str(x.clone())).collect()),
            ),
            (
                "err_ty".into(),
                f.err_ty.as_ref().map(tyref_json).unwrap_or(Json::Null),
            ),
            ("effect_span_end".into(), Json::Int(f.effect_span_end as i128)),
            (
                "reqs".into(),
                Json::Array(f.reqs.iter().map(expr_json).collect()),
            ),
            (
                "enss".into(),
                Json::Array(f.enss.iter().map(expr_json).collect()),
            ),
            (
                "body".into(),
                Json::Array(f.body.iter().map(stmt_json).collect()),
            ),
            ("attrs".into(), attrs_json(&f.attrs)),
            ("span".into(), span_json(f.span)),
            ("title".into(), jstr(&f.title)),
            ("is_async".into(), Json::Bool(f.is_async)),
            ("is_extern".into(), Json::Bool(f.is_extern)),
        ]),
        Item::Type(t) => obj(vec![
            ("kind".into(), jstr(&t.kind)),
            ("name".into(), jstr(&t.name)),
            ("pub".into(), Json::Bool(t.pub_)),
            (
                "fields".into(),
                Json::Array(
                    t.fields
                        .iter()
                        .map(|(n, ty)| Json::Array(vec![jstr(n), tyref_json(ty)]))
                        .collect(),
                ),
            ),
            (
                "base".into(),
                t.base.as_ref().map(tyref_json).unwrap_or(Json::Null),
            ),
            (
                "where".into(),
                t.where_
                    .as_ref()
                    .map(|x| expr_json(x))
                    .unwrap_or(Json::Null),
            ),
            ("attrs".into(), attrs_json(&t.attrs)),
            ("span".into(), span_json(t.span)),
        ]),
        Item::Enum(e) => obj(vec![
            ("kind".into(), jstr("EnumDef")),
            ("name".into(), jstr(&e.name)),
            ("pub".into(), Json::Bool(e.pub_)),
            (
                "variants".into(),
                Json::Array(e.variants.iter().map(|x| Json::Str(x.clone())).collect()),
            ),
            ("attrs".into(), attrs_json(&e.attrs)),
            ("span".into(), span_json(e.span)),
        ]),
    }
}

/// `ast_projection(prog)` over ordered `(module, FileAST)` pairs:
/// modules sorted by name, items in file order. Imports are not
/// projected (matching Python).
pub fn program_json(modules: &[(String, FileAst)]) -> Json {
    let mut sorted: Vec<&(String, FileAst)> = modules.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mods: Vec<(String, Json)> = sorted
        .iter()
        .map(|(name, f)| {
            (
                name.clone(),
                Json::Array(f.items.iter().map(item_json).collect()),
            )
        })
        .collect();
    obj(vec![
        ("kind".into(), jstr("Program")),
        ("modules".into(), Json::Object(mods)),
    ])
}
