//! AST nodes (docs/rust-port.md §3.2) — 1:1 mirror of `ast_nodes.py`
//! dataclass shapes, including Python's tagged-struct layout
//! (`Expr { kind, span, value, args, a, b, items, params, body }`)
//! rather than idiomatic per-variant payloads. The checker and
//! formatter dispatch on the `kind` string exactly as Python does,
//! which keeps the port a transcription exercise.
//!
//! Field-name deviations forced by Rust keywords are written `pub_`
//! (Python `pub`), `is_mut` (Python `mut`) and `where_` (Python
//! `where`); the JSON projection emits the Python field names.

use crate::span::Span;

pub use crate::span::Span as ZERO_SPAN;
pub const ZERO: Span = Span::ZERO;

// ------------------------------------------------------------------ types
#[derive(Debug, Clone, PartialEq)]
pub enum TyArg {
    Ref(Box<TyRef>),
    Int(i128),
    Attr(AttrArg),
    /// Inline-enum variant name (`enum[A, B]` stores plain strings).
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TyRef {
    pub name: String,
    pub args: Vec<TyArg>,
    pub own: String, // "", "~", "own"
    pub opt: bool,
    pub span: Span,
}

impl TyRef {
    pub fn new(name: &str, span: Span) -> Self {
        TyRef {
            name: name.to_string(),
            args: Vec::new(),
            own: String::new(),
            opt: false,
            span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AttrArg {
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attr {
    pub name: String,
    pub args: Vec<String>, // raw token texts
    pub span: Span,
}

// ------------------------------------------------------------------ exprs
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ExprValue {
    #[default]
    None,
    Int(i128),
    Float(f64),
    Str(String),
    Bool(bool),
    Name(String),
    Op(String),
}

impl ExprValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            ExprValue::Str(s) | ExprValue::Name(s) | ExprValue::Op(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i128> {
        match self {
            ExprValue::Int(i) => Some(*i),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CasePayload {
    Expr(Box<Expr>),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchCase {
    pub pattern: Pattern,
    pub payload: CasePayload,
    pub is_block: bool,
}

/// Python `Expr.items` is untyped: list elems are `Expr`, dict entries
/// are `(Expr, Expr)` pairs, match cases are `(Pattern, payload, bool)`.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprItem {
    Expr(Expr),
    Pair(Box<Expr>, Box<Expr>),
    Case(MatchCase),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Expr {
    pub kind: String,
    pub span: Span,
    pub value: ExprValue,
    pub args: Vec<String>, // generic type-arg texts (call)
    pub a: Option<Box<Expr>>,
    pub b: Option<Box<Expr>>,
    pub items: Vec<ExprItem>,
    pub params: Vec<Param>, // lambda params
    pub body: Option<Box<Expr>>, // lambda body
}

impl Expr {
    pub fn new(kind: &str, span: Span, value: ExprValue) -> Self {
        Expr {
            kind: kind.to_string(),
            span,
            value,
            ..Default::default()
        }
    }

    pub fn is_kind(&self, k: &str) -> bool {
        self.kind == k
    }

    /// Items as plain exprs (list/call/par payloads); other item shapes
    /// are skipped, matching kind-directed Python consumers.
    pub fn expr_items(&self) -> Vec<&Expr> {
        self.items
            .iter()
            .filter_map(|it| match it {
                ExprItem::Expr(e) => Some(e),
                _ => None,
            })
            .collect()
    }
}

// ------------------------------------------------------------------ stmts
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stmt {
    pub kind: String,
    pub span: Span,
    pub name: String,
    pub own: String,
    pub ty: Option<TyRef>,
    pub expr: Option<Box<Expr>>,
    pub cond: Option<Box<Expr>>,
    pub then: Vec<Stmt>,
    pub els: Vec<Stmt>,
    pub var: String,
    pub target: Option<Box<Expr>>,
    pub cases: Vec<MatchCase>,
    pub mock_eff: String,
    pub is_mut: bool, // Python field: `mut`
}

impl Stmt {
    pub fn new(kind: &str, span: Span) -> Self {
        Stmt {
            kind: kind.to_string(),
            span,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pattern {
    pub kind: String,
    pub value: ExprValue,
    pub span: Span,
    pub args: Vec<Pattern>,
}

// ------------------------------------------------------------------ items
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Param {
    pub name: String,
    pub ty: Option<TyRef>,
    pub own: String,
    pub attrs: Vec<Attr>,
    pub span: Span,
}

impl Param {
    pub fn secret(&self) -> bool {
        self.attrs.iter().any(|a| a.name == "secret")
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FnDef {
    pub name: String,
    pub pub_: bool,
    pub params: Vec<Param>,
    pub generics: Vec<(String, String)>,
    pub ret: Option<TyRef>,
    pub effects: Vec<String>,
    pub err_ty: Option<TyRef>, // !Err(T) payload constraint
    pub effect_span_end: i64, // byte offset for agent fix insertion
    pub reqs: Vec<Expr>,
    pub enss: Vec<Expr>,
    pub body: Vec<Stmt>,
    pub attrs: Vec<Attr>,
    pub span: Span,
    pub kind: String, // fn | test | prop | verify
    pub title: String,
    pub is_async: bool,
    pub is_extern: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TypeDef {
    pub name: String,
    pub pub_: bool,
    pub kind: String, // struct | alias(refined)
    pub fields: Vec<(String, TyRef)>,
    pub base: Option<TyRef>,
    pub where_: Option<Box<Expr>>, // Python field: `where`
    pub attrs: Vec<Attr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct EnumDef {
    pub name: String,
    pub pub_: bool,
    pub variants: Vec<String>,
    pub attrs: Vec<Attr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Fn(FnDef),
    Type(TypeDef),
    Enum(EnumDef),
}

impl Item {
    pub fn name(&self) -> &str {
        match self {
            Item::Fn(f) => &f.name,
            Item::Type(t) => &t.name,
            Item::Enum(e) => &e.name,
        }
    }

    /// Python `type(it).__name__`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Item::Fn(_) => "FnDef",
            Item::Type(_) => "TypeDef",
            Item::Enum(_) => "EnumDef",
        }
    }

    pub fn attrs(&self) -> &Vec<Attr> {
        match self {
            Item::Fn(f) => &f.attrs,
            Item::Type(t) => &t.attrs,
            Item::Enum(e) => &e.attrs,
        }
    }

    pub fn is_pub(&self) -> bool {
        match self {
            Item::Fn(f) => f.pub_,
            Item::Type(t) => t.pub_,
            Item::Enum(e) => e.pub_,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FileAst {
    pub imports: Vec<(String, Vec<String>, Span)>,
    pub items: Vec<Item>,
    pub module: String,
    pub path: String,
}
