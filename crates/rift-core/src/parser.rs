//! Indentation-aware Pratt parser (docs/rust-port.md §3.3) — transcription
//! of `parser.py`. Contracts (req/ens) are the first indented lines of
//! a function body; `async`/`extern`/`verify`/`par`/`old` are
//! contextual idents resolved here, not in the lexer.

use crate::ast::*;
use crate::lexer::{lex, py_repr_value, LexError, TokKind, Token, TokenValue};
use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub code: String,
    pub msg: String,
    pub span: Span,
}

impl ParseError {
    pub fn new(code: &str, msg: String, span: Span) -> Self {
        ParseError {
            code: code.to_string(),
            msg,
            span,
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}
impl std::error::Error for ParseError {}

/// Parse-or-lex failure, mirroring Python's two exception types.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceError {
    Lex(LexError),
    Parse(ParseError),
}

impl SourceError {
    pub fn code(&self) -> &str {
        match self {
            SourceError::Lex(e) => &e.code,
            SourceError::Parse(e) => &e.code,
        }
    }
    pub fn msg(&self) -> &str {
        match self {
            SourceError::Lex(e) => &e.msg,
            SourceError::Parse(e) => &e.msg,
        }
    }
    pub fn span(&self) -> Span {
        match self {
            SourceError::Lex(e) => e.span,
            SourceError::Parse(e) => e.span,
        }
    }
    /// Python `f"{type(e).__name__}: {e}"` as used in the golden corpus.
    pub fn type_prefixed(&self) -> String {
        match self {
            SourceError::Lex(e) => format!("LexError: {}", e.msg),
            SourceError::Parse(e) => format!("ParseError: {}", e.msg),
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg())
    }
}
impl std::error::Error for SourceError {}
impl From<LexError> for SourceError {
    fn from(e: LexError) -> Self {
        SourceError::Lex(e)
    }
}
impl From<ParseError> for SourceError {
    fn from(e: ParseError) -> Self {
        SourceError::Parse(e)
    }
}

type PResult<T> = Result<T, ParseError>;

fn binop_info(kind: TokKind) -> Option<(i32, &'static str)> {
    use TokKind::*;
    Some(match kind {
        EqEq => (3, "=="),
        BangEq => (3, "!="),
        Lt => (4, "<"),
        LtEq => (4, "<="),
        Gt => (4, ">"),
        GtEq => (4, ">="),
        Plus => (5, "+"),
        Minus => (5, "-"),
        Star => (6, "*"),
        Slash => (6, "/"),
        Percent => (6, "%"),
        Amp => (6, "&"),
        Caret => (6, "^"),
        _ => return None,
    })
}

fn token_text(t: &Token) -> String {
    match &t.value {
        Some(TokenValue::Str(s)) => s.clone(),
        Some(TokenValue::Int(i)) => i.to_string(),
        None => t.kind.name().to_string(),
    }
}

fn expect_str_value(t: &Token) -> String {
    match &t.value {
        Some(TokenValue::Str(s)) => s.clone(),
        Some(TokenValue::Int(i)) => i.to_string(),
        None => String::new(),
    }
}

pub struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

impl Parser {
    pub fn new(toks: Vec<Token>) -> Self {
        Parser { toks, pos: 0 }
    }

    fn peek(&self) -> &Token {
        &self.toks[(self.pos).min(self.toks.len() - 1)]
    }

    fn peek_k(&self, k: usize) -> &Token {
        &self.toks[(self.pos + k).min(self.toks.len() - 1)]
    }

    fn next_tok(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at(&self, kind: TokKind) -> bool {
        self.peek().kind == kind
    }

    fn at_ident(&self, word: &str) -> bool {
        self.peek().kind == TokKind::Ident && self.peek().ident() == Some(word)
    }

    fn eat(&mut self, kind: TokKind) -> Option<Token> {
        if self.at(kind) {
            Some(self.next_tok())
        } else {
            None
        }
    }

    fn expect(&mut self, kind: TokKind, what: &str) -> PResult<Token> {
        let t = self.peek().clone();
        if t.kind != kind {
            return Err(ParseError::new(
                "E010",
                format!(
                    "expected {} but found {} {}",
                    if what.is_empty() { kind.name() } else { what },
                    t.kind.name(),
                    py_repr_value(&t.value)
                ),
                t.span,
            ));
        }
        Ok(self.next_tok())
    }

    fn skip_newlines(&mut self) {
        while self.at(TokKind::Newline) {
            self.next_tok();
        }
    }

    fn stmt_end(&mut self, expr_kind: Option<&str>) -> PResult<()> {
        if self.at(TokKind::Newline) {
            self.next_tok();
            return Ok(());
        }
        if expr_kind == Some("match") {
            return Ok(());
        }
        self.expect(TokKind::Newline, "newline after statement")?;
        Ok(())
    }

    // -- file ----------------------------------------------------------
    pub fn parse_file(&mut self, module: &str, path: &str) -> PResult<FileAst> {
        let mut f = FileAst {
            module: module.to_string(),
            path: path.to_string(),
            ..Default::default()
        };
        self.skip_newlines();
        while self.at(TokKind::KwUse) {
            f.imports.push(self.parse_import()?);
            self.skip_newlines();
        }
        while !self.at(TokKind::Eof) {
            self.skip_newlines();
            if self.at(TokKind::Eof) {
                break;
            }
            if let Some(item) = self.parse_top_item()? {
                f.items.push(item);
            }
            self.skip_newlines();
        }
        Ok(f)
    }

    fn parse_import(&mut self) -> PResult<(String, Vec<String>, Span)> {
        let start = self.expect(TokKind::KwUse, "")?.span;
        let mut parts: Vec<String> = Vec::new();
        let mut tree: Vec<String> = Vec::new();
        parts.push(expect_str_value(&self.expect(TokKind::Ident, "module path")?));
        while self.at(TokKind::Slash) {
            self.next_tok();
            if self.at(TokKind::LBrace) {
                self.next_tok();
                loop {
                    let mut sub = expect_str_value(&self.expect(TokKind::Ident, "")?);
                    while self.at(TokKind::Slash) {
                        self.next_tok();
                        sub.push('/');
                        sub.push_str(&expect_str_value(&self.expect(TokKind::Ident, "")?));
                    }
                    tree.push(sub);
                    if !self.eat(TokKind::Comma).is_some() {
                        break;
                    }
                }
                self.expect(TokKind::RBrace, "")?;
                break;
            }
            parts.push(expect_str_value(&self.expect(TokKind::Ident, "")?));
        }
        self.expect(TokKind::Newline, "end of import")?;
        Ok((parts.join("/"), tree, start))
    }

    fn parse_attrs(&mut self) -> PResult<Vec<Attr>> {
        let mut attrs = Vec::new();
        while self.at(TokKind::At) {
            let sp = self.next_tok().span;
            let name_tok = self.expect(TokKind::Ident, "attribute name")?;
            let mut args: Vec<String> = Vec::new();
            if self.eat(TokKind::LParen).is_some() {
                let mut depth = 1;
                while depth != 0 {
                    let t = self.next_tok();
                    match t.kind {
                        TokKind::LParen => depth += 1,
                        TokKind::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        TokKind::Ident | TokKind::Str => {
                            args.push(expect_str_value(&t));
                        }
                        TokKind::Int => args.push(expect_str_value(&t)),
                        TokKind::Comma => continue,
                        TokKind::Eof => break,
                        _ => args.push(token_text(&t)),
                    }
                }
            }
            attrs.push(Attr {
                name: expect_str_value(&name_tok),
                args,
                span: sp,
            });
            self.expect(TokKind::Newline, "newline after attribute")?;
        }
        Ok(attrs)
    }

    fn parse_top_item(&mut self) -> PResult<Option<Item>> {
        let attrs = self.parse_attrs()?;
        let pub_ = self.eat(TokKind::KwPub).is_some();
        let t = self.peek().clone();
        match t.kind {
            TokKind::KwType => return Ok(Some(Item::Type(self.parse_type_def(pub_, attrs)?))),
            TokKind::KwEnum => {
                return Ok(Some(Item::Enum(self.parse_enum_def(pub_, attrs)?)))
            }
            TokKind::KwFn => {
                return Ok(Some(Item::Fn(self.parse_fn_def(pub_, attrs, "fn", false, false)?)))
            }
            TokKind::Ident if t.ident() == Some("async") && self.peek_k(1).kind == TokKind::KwFn => {
                self.next_tok();
                return Ok(Some(Item::Fn(self.parse_fn_def(pub_, attrs, "fn", true, false)?)));
            }
            TokKind::Ident if t.ident() == Some("extern") && self.peek_k(1).kind == TokKind::KwFn => {
                self.next_tok();
                return Ok(Some(Item::Fn(self.parse_fn_def(pub_, attrs, "fn", false, true)?)));
            }
            TokKind::KwTest | TokKind::KwProp => {
                let kind = if t.kind == TokKind::KwTest { "test" } else { "prop" };
                return Ok(Some(Item::Fn(self.parse_test_def(pub_, attrs, kind)?)));
            }
            _ => {}
        }
        if self.at_ident("verify") {
            return Ok(Some(Item::Fn(self.parse_test_def(pub_, attrs, "verify")?)));
        }
        Err(ParseError::new(
            "E011",
            format!("expected top-level item, found {}", t.kind.name()),
            t.span,
        ))
    }

    // -- fn / test -----------------------------------------------------
    fn parse_fn_def(
        &mut self,
        pub_: bool,
        attrs: Vec<Attr>,
        kind: &str,
        is_async: bool,
        is_extern: bool,
    ) -> PResult<FnDef> {
        let sp = self.expect(TokKind::KwFn, "")?.span;
        let name = expect_str_value(&self.expect(TokKind::Ident, "function name")?);
        let mut generics: Vec<(String, String)> = Vec::new();
        if self.at(TokKind::LBracket) {
            self.next_tok();
            while !self.at(TokKind::RBracket) {
                let gname = expect_str_value(&self.expect(TokKind::Ident, "generic parameter")?);
                let mut bound = String::new();
                if self.eat(TokKind::Colon).is_some() {
                    bound = self.parse_type()?.name;
                }
                generics.push((gname, bound));
                if !self.eat(TokKind::Comma).is_some() {
                    break;
                }
            }
            self.expect(TokKind::RBracket, "")?;
        }
        let params = if self.at(TokKind::LParen) {
            self.parse_params()?
        } else {
            Vec::new()
        };
        let ret = if self.eat(TokKind::Arrow).is_some() {
            Some(self.parse_type()?)
        } else {
            None
        };
        let mut effects: Vec<String> = Vec::new();
        let mut err_ty: Option<TyRef> = None;
        let mut eff_end: i64 = self.peek().span.start as i64;
        if self.at(TokKind::Bang) {
            self.next_tok();
            loop {
                let tok = self.expect(TokKind::Ident, "effect name")?;
                let ename = expect_str_value(&tok);
                eff_end = tok.span.end as i64;
                if ename == "Err" && self.at(TokKind::LParen) {
                    self.next_tok();
                    err_ty = Some(self.parse_type()?);
                    let rt = self.expect(TokKind::RParen, "")?;
                    eff_end = rt.span.end as i64;
                }
                effects.push(ename);
                if !self.eat(TokKind::Comma).is_some() {
                    break;
                }
            }
        }
        if is_extern {
            self.expect(TokKind::Newline, "newline after extern declaration")?;
            return Ok(FnDef {
                name,
                pub_,
                params,
                generics,
                ret,
                effects,
                err_ty,
                effect_span_end: eff_end,
                reqs: Vec::new(),
                enss: Vec::new(),
                body: Vec::new(),
                attrs,
                span: sp,
                kind: kind.to_string(),
                title: String::new(),
                is_async: false,
                is_extern: true,
            });
        }
        self.expect(TokKind::Colon, "':' opening function body")?;
        let (body, reqs, enss) = self.parse_fn_body()?;
        Ok(FnDef {
            name,
            pub_,
            params,
            generics,
            ret,
            effects,
            err_ty,
            effect_span_end: eff_end,
            reqs,
            enss,
            body,
            attrs,
            span: sp,
            kind: kind.to_string(),
            title: String::new(),
            is_async,
            is_extern: false,
        })
    }

    fn parse_fn_body(&mut self) -> PResult<(Vec<Stmt>, Vec<Expr>, Vec<Expr>)> {
        self.expect(TokKind::Newline, "newline after ':'")?;
        self.expect(TokKind::Indent, "indented function body")?;
        let mut reqs: Vec<Expr> = Vec::new();
        let mut enss: Vec<Expr> = Vec::new();
        while self.at(TokKind::KwReq) || self.at(TokKind::KwEns) {
            let is_req = self.at(TokKind::KwReq);
            self.next_tok();
            let expr = self.parse_expr(0)?;
            if is_req {
                reqs.push(expr);
            } else {
                enss.push(expr);
            }
            self.expect(TokKind::Newline, "newline after contract")?;
        }
        let body = self.parse_block_stmts()?;
        self.expect(TokKind::Dedent, "end of function body")?;
        Ok((body, reqs, enss))
    }

    fn parse_test_def(
        &mut self,
        pub_: bool,
        attrs: Vec<Attr>,
        kind: &str,
    ) -> PResult<FnDef> {
        let sp = self.next_tok().span;
        let name = expect_str_value(&self.expect(TokKind::Str, "test name string")?);
        let params = if self.at(TokKind::LParen) {
            self.parse_params()?
        } else {
            Vec::new()
        };
        self.expect(TokKind::Colon, "':' opening test body")?;
        let (body, reqs, enss) = self.parse_fn_body()?;
        let safe: String = name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' })
            .collect();
        Ok(FnDef {
            name: format!("test_{}", safe),
            pub_,
            params,
            generics: Vec::new(),
            ret: None,
            effects: Vec::new(),
            err_ty: None,
            effect_span_end: 0,
            reqs,
            enss,
            body,
            attrs,
            span: sp,
            kind: kind.to_string(),
            title: name,
            is_async: false,
            is_extern: false,
        })
    }

    fn parse_params(&mut self) -> PResult<Vec<Param>> {
        self.expect(TokKind::LParen, "")?;
        let mut params: Vec<Param> = Vec::new();
        if self.eat(TokKind::RParen).is_some() {
            return Ok(params);
        }
        loop {
            let mut pattrs: Vec<Attr> = Vec::new();
            while self.at(TokKind::At) {
                let sp = self.next_tok().span;
                let aname = expect_str_value(&self.expect(TokKind::Ident, "")?);
                let mut aargs: Vec<String> = Vec::new();
                if self.eat(TokKind::LParen).is_some() {
                    let mut depth = 1;
                    while depth != 0 {
                        let t = self.next_tok();
                        match t.kind {
                            TokKind::LParen => depth += 1,
                            TokKind::RParen => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            TokKind::Ident | TokKind::Str | TokKind::Int => {
                                aargs.push(expect_str_value(&t));
                            }
                            TokKind::Eof => break,
                            _ => {}
                        }
                    }
                }
                pattrs.push(Attr {
                    name: aname,
                    args: aargs,
                    span: sp,
                });
            }
            let mut own = String::new();
            if self.at(TokKind::Tilde) {
                self.next_tok();
                own = "~".to_string();
            } else if self.at_ident("own") {
                self.next_tok();
                own = "own".to_string();
            }
            let name_tok = self.expect(TokKind::Ident, "parameter name")?;
            let ty = if self.eat(TokKind::Colon).is_some() {
                Some(self.parse_type()?)
            } else {
                None
            };
            params.push(Param {
                name: expect_str_value(&name_tok),
                ty,
                own,
                attrs: pattrs,
                span: name_tok.span,
            });
            if self.eat(TokKind::RParen).is_some() {
                break;
            }
            self.expect(TokKind::Comma, "',' between parameters")?;
        }
        Ok(params)
    }

    // -- type / enum ---------------------------------------------------
    fn parse_type_def(&mut self, pub_: bool, attrs: Vec<Attr>) -> PResult<TypeDef> {
        let sp = self.expect(TokKind::KwType, "")?.span;
        let name = expect_str_value(&self.expect(TokKind::Ident, "type name")?);
        self.expect(TokKind::Colon, "':' after type name")?;
        if self.at(TokKind::Newline) {
            self.next_tok();
            self.expect(TokKind::Indent, "indented struct fields")?;
            let mut fields: Vec<(String, TyRef)> = Vec::new();
            while !self.at(TokKind::Dedent) {
                let fname = expect_str_value(&self.expect(TokKind::Ident, "field name")?);
                self.expect(TokKind::Colon, "")?;
                let fty = self.parse_type()?;
                fields.push((fname, fty));
                self.expect(TokKind::Newline, "")?;
            }
            self.expect(TokKind::Dedent, "")?;
            return Ok(TypeDef {
                name,
                pub_,
                kind: "struct".to_string(),
                fields,
                base: None,
                where_: None,
                attrs,
                span: sp,
            });
        }
        if self.at(TokKind::LBrace) {
            self.next_tok();
            let mut fields: Vec<(String, TyRef)> = Vec::new();
            if !self.at(TokKind::RBrace) {
                loop {
                    let fname = expect_str_value(&self.expect(TokKind::Ident, "")?);
                    self.expect(TokKind::Colon, "")?;
                    let fty = self.parse_type()?;
                    fields.push((fname, fty));
                    if !self.eat(TokKind::Comma).is_some() {
                        break;
                    }
                }
            }
            self.expect(TokKind::RBrace, "")?;
            self.expect(TokKind::Newline, "")?;
            return Ok(TypeDef {
                name,
                pub_,
                kind: "struct".to_string(),
                fields,
                base: None,
                where_: None,
                attrs,
                span: sp,
            });
        }
        let base = self.parse_type()?;
        let mut where_ = None;
        if self.at_ident("where") {
            self.next_tok();
            where_ = Some(Box::new(self.parse_expr(0)?));
        }
        self.expect(TokKind::Newline, "newline after type definition")?;
        Ok(TypeDef {
            name,
            pub_,
            kind: "alias".to_string(),
            fields: Vec::new(),
            base: Some(base),
            where_,
            attrs,
            span: sp,
        })
    }

    fn parse_enum_def(&mut self, pub_: bool, attrs: Vec<Attr>) -> PResult<EnumDef> {
        let sp = self.expect(TokKind::KwEnum, "")?.span;
        let name = expect_str_value(&self.expect(TokKind::Ident, "type name")?);
        self.expect(TokKind::Colon, "")?;
        let mut variants: Vec<String> = Vec::new();
        if self.at(TokKind::Newline) {
            self.next_tok();
            self.expect(TokKind::Indent, "")?;
            while !self.at(TokKind::Dedent) {
                variants.push(expect_str_value(&self.expect(TokKind::Ident, "variant")?));
                self.expect(TokKind::Newline, "")?;
            }
            self.expect(TokKind::Dedent, "")?;
        } else {
            loop {
                variants.push(expect_str_value(&self.expect(TokKind::Ident, "")?));
                if !self.eat(TokKind::Comma).is_some() {
                    break;
                }
            }
            self.expect(TokKind::Newline, "")?;
        }
        Ok(EnumDef {
            name,
            pub_,
            variants,
            attrs,
            span: sp,
        })
    }

    // -- types ---------------------------------------------------------
    fn parse_type(&mut self) -> PResult<TyRef> {
        let mut own = String::new();
        let sp = self.peek().span;
        if self.at(TokKind::Tilde) {
            self.next_tok();
            own = "~".to_string();
        } else if self.at_ident("own") {
            self.next_tok();
            own = "own".to_string();
        }
        let mut ty: TyRef;
        if self.at(TokKind::LBracket) {
            self.next_tok();
            let inner = self.parse_type()?;
            self.expect(TokKind::RBracket, "")?;
            ty = TyRef {
                name: "list".to_string(),
                args: vec![TyArg::Ref(Box::new(inner))],
                own,
                opt: false,
                span: sp,
            };
        } else if self.at(TokKind::KwEnum) {
            self.next_tok();
            self.expect(TokKind::LBracket, "")?;
            let mut variants: Vec<TyArg> = Vec::new();
            while !self.at(TokKind::RBracket) {
                variants.push(TyArg::Text(expect_str_value(
                    &self.expect(TokKind::Ident, "")?,
                )));
                if !self.eat(TokKind::Comma).is_some() {
                    break;
                }
            }
            self.expect(TokKind::RBracket, "")?;
            ty = TyRef {
                name: "enum".to_string(),
                args: variants,
                own,
                opt: false,
                span: sp,
            };
        } else if self.at(TokKind::KwFn) {
            self.next_tok();
            self.expect(TokKind::LParen, "")?;
            let mut params: Vec<TyArg> = Vec::new();
            while !self.at(TokKind::RParen) {
                params.push(TyArg::Ref(Box::new(self.parse_type()?)));
                if !self.eat(TokKind::Comma).is_some() {
                    break;
                }
            }
            self.expect(TokKind::RParen, "")?;
            self.expect(TokKind::Arrow, "'->' in fn type")?;
            params.push(TyArg::Ref(Box::new(self.parse_type()?)));
            ty = TyRef {
                name: "fn".to_string(),
                args: params,
                own,
                opt: false,
                span: sp,
            };
        } else if self.at(TokKind::Ident)
            && self.peek().ident() == Some("vec")
            && self.peek_k(1).kind == TokKind::LBracket
        {
            self.next_tok();
            self.next_tok();
            let elem = self.parse_type()?;
            self.expect(TokKind::Comma, "")?;
            let n = self.expect(TokKind::Int, "vector width")?.int_value().unwrap_or(0);
            self.expect(TokKind::RBracket, "")?;
            ty = TyRef {
                name: "vec".to_string(),
                args: vec![TyArg::Ref(Box::new(elem)), TyArg::Int(n)],
                own,
                opt: false,
                span: sp,
            };
        } else {
            let name = expect_str_value(&self.expect(TokKind::Ident, "type name")?);
            let mut args: Vec<TyArg> = Vec::new();
            if self.at(TokKind::LBracket) {
                self.next_tok();
                while !self.at(TokKind::RBracket) {
                    if self.at(TokKind::At) {
                        self.next_tok();
                        let an = expect_str_value(&self.expect(TokKind::Ident, "")?);
                        let mut atext = an.clone();
                        if self.eat(TokKind::LParen).is_some() {
                            let mut inner: Vec<String> = Vec::new();
                            let mut depth = 1;
                            while depth != 0 {
                                let t = self.next_tok();
                                match t.kind {
                                    TokKind::LParen => depth += 1,
                                    TokKind::RParen => {
                                        depth -= 1;
                                        if depth == 0 {
                                            break;
                                        }
                                    }
                                    TokKind::Int => inner.push(expect_str_value(&t)),
                                    TokKind::Ident => inner.push(expect_str_value(&t)),
                                    TokKind::Eof => break,
                                    _ => {}
                                }
                            }
                            atext = format!("@{}({})", an, inner.join(","));
                        }
                        args.push(TyArg::Attr(AttrArg { name: an, text: atext }));
                    } else if self.at(TokKind::Int) {
                        args.push(TyArg::Int(self.next_tok().int_value().unwrap_or(0)));
                    } else {
                        args.push(TyArg::Ref(Box::new(self.parse_type()?)));
                    }
                    if !self.eat(TokKind::Comma).is_some() {
                        break;
                    }
                }
                self.expect(TokKind::RBracket, "")?;
            }
            ty = TyRef {
                name,
                args,
                own,
                opt: false,
                span: sp,
            };
        }
        while self.at(TokKind::Question) {
            self.next_tok();
            ty.opt = true;
        }
        Ok(ty)
    }

    // -- statements ----------------------------------------------------
    fn parse_open_block(&mut self) -> PResult<Vec<Stmt>> {
        self.expect(TokKind::Colon, "':' opening block")?;
        self.expect(TokKind::Newline, "newline after ':'")?;
        self.expect(TokKind::Indent, "indented block")?;
        let body = self.parse_block_stmts()?;
        self.expect(TokKind::Dedent, "end of block")?;
        Ok(body)
    }

    fn parse_block_stmts(&mut self) -> PResult<Vec<Stmt>> {
        let mut stmts = Vec::new();
        while !self.at(TokKind::Dedent) && !self.at(TokKind::Eof) {
            self.skip_newlines();
            if self.at(TokKind::Dedent) || self.at(TokKind::Eof) {
                break;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn looks_like_assign(&self) -> bool {
        let mut i = self.pos;
        if self.toks[i].kind != TokKind::Ident {
            return false;
        }
        i += 1;
        while i < self.toks.len() {
            let k = self.toks[i].kind;
            if k == TokKind::Dot && i + 1 < self.toks.len() && self.toks[i + 1].kind == TokKind::Ident {
                i += 2;
            } else if k == TokKind::LBracket {
                let mut depth = 1;
                i += 1;
                while i < self.toks.len() && depth != 0 {
                    match self.toks[i].kind {
                        TokKind::LBracket => depth += 1,
                        TokKind::RBracket => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            } else {
                break;
            }
        }
        i < self.toks.len() && self.toks[i].kind == TokKind::Eq
    }

    fn parse_stmt(&mut self) -> PResult<Stmt> {
        let t = self.peek().clone();
        if t.kind == TokKind::KwLet || t.kind == TokKind::KwMut {
            self.next_tok();
            let mut own = String::new();
            if self.at_ident("own") {
                self.next_tok();
                own = "own".to_string();
            } else if self.at(TokKind::Tilde) {
                self.next_tok();
                own = "~".to_string();
            }
            let name_tok = self.expect(TokKind::Ident, "binding name")?;
            let ty = if self.eat(TokKind::Colon).is_some() {
                Some(self.parse_type()?)
            } else {
                None
            };
            self.expect(TokKind::Eq, "'=' in let binding")?;
            let expr = self.parse_expr(0)?;
            let ek = expr.kind.clone();
            self.stmt_end(Some(&ek))?;
            return Ok(Stmt {
                kind: "let".to_string(),
                span: t.span,
                name: expect_str_value(&name_tok),
                own,
                ty,
                expr: Some(Box::new(expr)),
                is_mut: t.kind == TokKind::KwMut,
                ..Default::default()
            });
        }
        if t.kind == TokKind::KwRet {
            self.next_tok();
            let expr = if !self.at(TokKind::Newline) {
                Some(Box::new(self.parse_expr(0)?))
            } else {
                None
            };
            let ek = expr.as_ref().map(|e| e.kind.clone());
            self.stmt_end(ek.as_deref())?;
            return Ok(Stmt {
                kind: "ret".to_string(),
                span: t.span,
                expr,
                ..Default::default()
            });
        }
        if t.kind == TokKind::KwIf {
            return self.parse_if();
        }
        if t.kind == TokKind::KwFor {
            return self.parse_for();
        }
        if t.kind == TokKind::KwMatch {
            return self.parse_match_stmt();
        }
        if t.kind == TokKind::KwWith {
            return self.parse_with();
        }
        if self.at_ident("while") {
            let sp = self.next_tok().span;
            let cond = self.parse_expr(0)?;
            let then = self.parse_open_block()?;
            return Ok(Stmt {
                kind: "while".to_string(),
                span: sp,
                cond: Some(Box::new(cond)),
                then,
                ..Default::default()
            });
        }
        if self.at_ident("assert") {
            let sp = self.next_tok().span;
            let expr = self.parse_expr(0)?;
            let ek = expr.kind.clone();
            self.stmt_end(Some(&ek))?;
            return Ok(Stmt {
                kind: "assert".to_string(),
                span: sp,
                expr: Some(Box::new(expr)),
                ..Default::default()
            });
        }
        if self.at_ident("inv") {
            // Loop invariant (v0.5.1, Rust prover): `inv <expr>`
            // as the first statement of a while body. Runtime
            // no-op (lowerer skips unknown kinds); the Tier-2
            // prover emits base/step/exit obligations for it.
            let sp = self.next_tok().span;
            let expr = self.parse_expr(0)?;
            let ek = expr.kind.clone();
            self.stmt_end(Some(&ek))?;
            return Ok(Stmt {
                kind: "inv".to_string(),
                span: sp,
                expr: Some(Box::new(expr)),
                ..Default::default()
            });
        }
        if self.looks_like_assign() {
            let atom = self.parse_atom()?;
            let target = self.parse_postfix(atom)?;
            let span = target.span;
            self.expect(TokKind::Eq, "")?;
            let expr = self.parse_expr(0)?;
            let ek = expr.kind.clone();
            self.stmt_end(Some(&ek))?;
            return Ok(Stmt {
                kind: "assign".to_string(),
                span,
                target: Some(Box::new(target)),
                expr: Some(Box::new(expr)),
                ..Default::default()
            });
        }
        let expr = self.parse_expr(0)?;
        let (span, ek) = (expr.span, expr.kind.clone());
        self.stmt_end(Some(&ek))?;
        Ok(Stmt {
            kind: "expr".to_string(),
            span,
            expr: Some(Box::new(expr)),
            ..Default::default()
        })
    }

    fn parse_if(&mut self) -> PResult<Stmt> {
        let sp = self.expect(TokKind::KwIf, "")?.span;
        let cond = self.parse_expr(0)?;
        let then = self.parse_open_block()?;
        let mut els: Vec<Stmt> = Vec::new();
        if self.at(TokKind::KwElse) {
            self.next_tok();
            if self.at(TokKind::KwIf) {
                els = vec![self.parse_if()?];
            } else {
                els = self.parse_open_block()?;
            }
        }
        Ok(Stmt {
            kind: "if".to_string(),
            span: sp,
            cond: Some(Box::new(cond)),
            then,
            els,
            ..Default::default()
        })
    }

    fn parse_for(&mut self) -> PResult<Stmt> {
        let sp = self.expect(TokKind::KwFor, "")?.span;
        let var = expect_str_value(&self.expect(TokKind::Ident, "loop variable")?);
        self.expect(TokKind::KwIn, "'in' in for loop")?;
        let expr = self.parse_expr(0)?;
        let then = self.parse_open_block()?;
        Ok(Stmt {
            kind: "for".to_string(),
            span: sp,
            var,
            expr: Some(Box::new(expr)),
            then,
            ..Default::default()
        })
    }

    fn parse_with(&mut self) -> PResult<Stmt> {
        let sp = self.expect(TokKind::KwWith, "")?.span;
        let expr = self.parse_expr(0)?;
        let then = self.parse_open_block()?;
        let mut eff = String::new();
        if expr.kind == "call" {
            if let Some(a) = &expr.a {
                if a.kind == "field" {
                    if let Some(aa) = &a.a {
                        if aa.kind == "var" {
                            eff = aa.value.as_str().unwrap_or("").to_string();
                        }
                    }
                }
            }
        }
        Ok(Stmt {
            kind: "with".to_string(),
            span: sp,
            expr: Some(Box::new(expr)),
            then,
            mock_eff: eff,
            ..Default::default()
        })
    }

    fn parse_pattern(&mut self) -> PResult<Pattern> {
        let t = self.peek().clone();
        if t.kind == TokKind::Ident && t.ident() == Some("_") {
            self.next_tok();
            return Ok(Pattern {
                kind: "wild".to_string(),
                value: ExprValue::None,
                span: t.span,
                args: Vec::new(),
            });
        }
        if t.kind == TokKind::Int {
            self.next_tok();
            return Ok(Pattern {
                kind: "int".to_string(),
                value: ExprValue::Int(t.int_value().unwrap_or(0)),
                span: t.span,
                args: Vec::new(),
            });
        }
        if t.kind == TokKind::Float {
            self.next_tok();
            return Ok(Pattern {
                kind: "float".to_string(),
                value: ExprValue::Str(expect_str_value(&t)),
                span: t.span,
                args: Vec::new(),
            });
        }
        if t.kind == TokKind::Str {
            self.next_tok();
            return Ok(Pattern {
                kind: "str".to_string(),
                value: ExprValue::Str(expect_str_value(&t)),
                span: t.span,
                args: Vec::new(),
            });
        }
        if t.kind == TokKind::Minus && self.peek_k(1).kind == TokKind::Int {
            self.next_tok();
            let v = self.next_tok();
            return Ok(Pattern {
                kind: "int".to_string(),
                value: ExprValue::Int(-v.int_value().unwrap_or(0)),
                span: t.span,
                args: Vec::new(),
            });
        }
        if t.kind == TokKind::Ident {
            self.next_tok();
            let word = expect_str_value(&t);
            let (kind, value) = match word.as_str() {
                "true" => ("bool", ExprValue::Bool(true)),
                "false" => ("bool", ExprValue::Bool(false)),
                "None" => ("none", ExprValue::None),
                _ => {
                    if word.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
                        ("variant", ExprValue::Name(word.clone()))
                    } else {
                        ("bind", ExprValue::Name(word.clone()))
                    }
                }
            };
            let mut args: Vec<Pattern> = Vec::new();
            if kind == "variant" && self.peek().kind == TokKind::LParen {
                self.next_tok();
                if self.peek().kind != TokKind::RParen {
                    loop {
                        args.push(self.parse_pattern()?);
                        if self.peek().kind == TokKind::Comma {
                            self.next_tok();
                            continue;
                        }
                        break;
                    }
                }
                self.expect(TokKind::RParen, "')' after pattern payload")?;
            }
            return Ok(Pattern {
                kind: kind.to_string(),
                value,
                span: t.span,
                args,
            });
        }
        Err(ParseError::new(
            "E012",
            format!("expected match pattern, found {}", t.kind.name()),
            t.span,
        ))
    }

    fn parse_match_stmt(&mut self) -> PResult<Stmt> {
        let sp = self.expect(TokKind::KwMatch, "")?.span;
        let subject = self.parse_expr(0)?;
        self.expect(TokKind::Colon, "':' opening match cases")?;
        self.expect(TokKind::Newline, "")?;
        self.expect(TokKind::Indent, "")?;
        let mut cases: Vec<MatchCase> = Vec::new();
        while !self.at(TokKind::Dedent) && !self.at(TokKind::Eof) {
            self.skip_newlines();
            if self.at(TokKind::Dedent) {
                break;
            }
            let pat = self.parse_pattern()?;
            self.expect(TokKind::Arrow, "'->' in match case")?;
            if self.at(TokKind::Colon) {
                let body = self.parse_open_block()?;
                cases.push(MatchCase {
                    pattern: pat,
                    payload: CasePayload::Block(body),
                    is_block: true,
                });
            } else {
                let expr = self.parse_expr(0)?;
                self.expect(TokKind::Newline, "")?;
                cases.push(MatchCase {
                    pattern: pat,
                    payload: CasePayload::Expr(Box::new(expr)),
                    is_block: false,
                });
            }
        }
        self.expect(TokKind::Dedent, "")?;
        Ok(Stmt {
            kind: "match".to_string(),
            span: sp,
            expr: Some(Box::new(subject)),
            cases,
            ..Default::default()
        })
    }

    // -- expressions (Pratt) -------------------------------------------
    fn parse_expr(&mut self, min_bp: i32) -> PResult<Expr> {
        let mut lhs = self.parse_unary()?;
        loop {
            let t = self.peek().clone();
            if t.kind == TokKind::Ident && matches!(t.ident(), Some("and") | Some("or")) {
                let word = t.ident().unwrap().to_string();
                let bp = if word == "or" { 1 } else { 2 };
                if bp <= min_bp {
                    break;
                }
                self.next_tok();
                let rhs = self.parse_expr(bp)?;
                lhs = Expr {
                    kind: "binop".to_string(),
                    span: t.span,
                    value: ExprValue::Op(word),
                    a: Some(Box::new(lhs)),
                    b: Some(Box::new(rhs)),
                    ..Default::default()
                };
                continue;
            }
            if t.kind == TokKind::DotDot || t.kind == TokKind::DotDotEq {
                if 2 <= min_bp {
                    break;
                }
                let op = if t.kind == TokKind::DotDot { ".." } else { "..=" };
                self.next_tok();
                let rhs = self.parse_unary()?;
                lhs = Expr {
                    kind: "range".to_string(),
                    span: t.span,
                    value: ExprValue::Op(op.to_string()),
                    a: Some(Box::new(lhs)),
                    b: Some(Box::new(rhs)),
                    ..Default::default()
                };
                continue;
            }
            let (bp, op) = match binop_info(t.kind) {
                Some(x) => x,
                None => break,
            };
            if bp <= min_bp {
                break;
            }
            self.next_tok();
            let rhs = self.parse_expr(bp)?;
            lhs = Expr {
                kind: "binop".to_string(),
                span: t.span,
                value: ExprValue::Op(op.to_string()),
                a: Some(Box::new(lhs)),
                b: Some(Box::new(rhs)),
                ..Default::default()
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        let t = self.peek().clone();
        if t.kind == TokKind::Question
            && self.peek_k(1).kind == TokKind::Question
            && self.peek_k(2).kind == TokKind::Question
        {
            self.next_tok();
            self.next_tok();
            self.next_tok();
            return Ok(Expr {
                kind: "hole".to_string(),
                span: t.span,
                ..Default::default()
            });
        }
        if t.kind == TokKind::Ident && t.ident() == Some("try") {
            self.next_tok();
            let inner = self.parse_unary()?;
            return Ok(Expr {
                kind: "try".to_string(),
                span: t.span,
                a: Some(Box::new(inner)),
                ..Default::default()
            });
        }
        if t.kind == TokKind::Minus {
            self.next_tok();
            let inner = self.parse_unary()?;
            return Ok(Expr {
                kind: "unop".to_string(),
                span: t.span,
                value: ExprValue::Op("-".to_string()),
                a: Some(Box::new(inner)),
                ..Default::default()
            });
        }
        if t.kind == TokKind::Bang {
            self.next_tok();
            let inner = self.parse_unary()?;
            return Ok(Expr {
                kind: "unop".to_string(),
                span: t.span,
                value: ExprValue::Op("!".to_string()),
                a: Some(Box::new(inner)),
                ..Default::default()
            });
        }
        if t.kind == TokKind::KwAwait {
            self.next_tok();
            let inner = self.parse_unary()?;
            return Ok(Expr {
                kind: "await".to_string(),
                span: t.span,
                value: ExprValue::None,
                a: Some(Box::new(inner)),
                ..Default::default()
            });
        }
        if t.kind == TokKind::Ident && t.ident() == Some("not") {
            self.next_tok();
            let inner = self.parse_unary()?;
            return Ok(Expr {
                kind: "unop".to_string(),
                span: t.span,
                value: ExprValue::Op("!".to_string()),
                a: Some(Box::new(inner)),
                ..Default::default()
            });
        }
        if t.kind == TokKind::KwMatch {
            let stmt = self.parse_match_stmt()?;
            let (span, subj, cases) = (stmt.span, stmt.expr, stmt.cases);
            let items: Vec<ExprItem> = cases.into_iter().map(ExprItem::Case).collect();
            return Ok(Expr {
                kind: "match".to_string(),
                span,
                value: ExprValue::None,
                a: subj,
                items,
                ..Default::default()
            });
        }
        let atom = self.parse_atom()?;
        self.parse_postfix(atom)
    }

    fn parse_postfix(&mut self, mut expr: Expr) -> PResult<Expr> {
        loop {
            let t = self.peek().clone();
            match t.kind {
                TokKind::LParen => {
                    let args = self.parse_call_args()?;
                    let items: Vec<ExprItem> = args.into_iter().map(ExprItem::Expr).collect();
                    expr = Expr {
                        kind: "call".to_string(),
                        span: expr.span,
                        value: ExprValue::None,
                        a: Some(Box::new(expr)),
                        items,
                        ..Default::default()
                    };
                }
                TokKind::LBracket => {
                    let save = self.pos;
                    let typeargs = self.try_type_args();
                    if typeargs.is_some() && self.at(TokKind::LParen) {
                        let args = self.parse_call_args()?;
                        let items: Vec<ExprItem> = args.into_iter().map(ExprItem::Expr).collect();
                        expr = Expr {
                            kind: "call".to_string(),
                            span: expr.span,
                            value: ExprValue::None,
                            args: typeargs.unwrap(),
                            a: Some(Box::new(expr)),
                            items,
                            ..Default::default()
                        };
                    } else {
                        self.pos = save;
                        self.next_tok();
                        let idx = self.parse_expr(0)?;
                        self.expect(TokKind::RBracket, "")?;
                        expr = Expr {
                            kind: "index".to_string(),
                            span: expr.span,
                            value: ExprValue::None,
                            a: Some(Box::new(expr)),
                            b: Some(Box::new(idx)),
                            ..Default::default()
                        };
                    }
                }
                TokKind::Dot => {
                    self.next_tok();
                    let name_tok = self.expect(TokKind::Ident, "field name after '.'")?;
                    expr = Expr {
                        kind: "field".to_string(),
                        span: expr.span,
                        value: ExprValue::Name(expect_str_value(&name_tok)),
                        a: Some(Box::new(expr)),
                        ..Default::default()
                    };
                }
                TokKind::Question => {
                    self.next_tok();
                    expr = Expr {
                        kind: "opt".to_string(),
                        span: t.span,
                        value: ExprValue::Op("?".to_string()),
                        a: Some(Box::new(expr)),
                        ..Default::default()
                    };
                }
                TokKind::Bang => {
                    self.next_tok();
                    expr = Expr {
                        kind: "force".to_string(),
                        span: t.span,
                        value: ExprValue::Op("!".to_string()),
                        a: Some(Box::new(expr)),
                        ..Default::default()
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn try_type_args(&mut self) -> Option<Vec<String>> {
        let save = self.pos;
        let mut depth: i32 = 0;
        let mut texts: Vec<String> = Vec::new();
        let mut cur = String::new();
        loop {
            let t = self.next_tok();
            if t.kind == TokKind::Eof {
                self.pos = save;
                return None;
            }
            if t.kind == TokKind::LBracket {
                depth += 1;
                if depth > 1 {
                    cur.push('[');
                }
                continue;
            }
            if t.kind == TokKind::RBracket {
                depth -= 1;
                if depth == 0 {
                    if !cur.is_empty() {
                        texts.push(cur.trim().to_string());
                    }
                    return Some(texts);
                }
                cur.push(']');
                continue;
            }
            if t.kind == TokKind::Comma && depth == 1 {
                texts.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            cur.push_str(&token_text(&t));
        }
    }

    fn parse_call_args(&mut self) -> PResult<Vec<Expr>> {
        self.expect(TokKind::LParen, "")?;
        let mut args: Vec<Expr> = Vec::new();
        if self.eat(TokKind::RParen).is_some() {
            return Ok(args);
        }
        loop {
            args.push(self.parse_expr(0)?);
            if self.eat(TokKind::RParen).is_some() {
                break;
            }
            self.expect(TokKind::Comma, "',' between arguments")?;
        }
        Ok(args)
    }

    fn parse_atom(&mut self) -> PResult<Expr> {
        let t = self.peek().clone();
        match t.kind {
            TokKind::Int => {
                self.next_tok();
                Ok(Expr::new("int", t.span, ExprValue::Int(t.int_value().unwrap_or(0))))
            }
            TokKind::Float => {
                self.next_tok();
                let raw = expect_str_value(&t);
                let v: f64 = raw.parse().unwrap_or(0.0);
                Ok(Expr::new("float", t.span, ExprValue::Float(v)))
            }
            TokKind::Str => {
                self.next_tok();
                Ok(Expr::new("str", t.span, ExprValue::Str(expect_str_value(&t))))
            }
            TokKind::Minus if self.peek_k(1).kind == TokKind::Int => {
                self.next_tok();
                let v = self.next_tok();
                Ok(Expr::new(
                    "int",
                    t.span,
                    ExprValue::Int(-v.int_value().unwrap_or(0)),
                ))
            }
            TokKind::LParen => {
                self.next_tok();
                let inner = self.parse_expr(0)?;
                self.expect(TokKind::RParen, "")?;
                let paren = Expr {
                    kind: "paren".to_string(),
                    span: t.span,
                    value: ExprValue::None,
                    a: Some(Box::new(inner)),
                    ..Default::default()
                };
                self.parse_postfix(paren)
            }
            TokKind::LBracket => {
                self.next_tok();
                let mut items: Vec<ExprItem> = Vec::new();
                if !self.at(TokKind::RBracket) {
                    loop {
                        items.push(ExprItem::Expr(self.parse_expr(0)?));
                        if self.eat(TokKind::RBracket).is_some() {
                            break;
                        }
                        self.expect(TokKind::Comma, "")?;
                    }
                } else {
                    self.next_tok();
                }
                Ok(Expr {
                    kind: "list".to_string(),
                    span: t.span,
                    value: ExprValue::None,
                    items,
                    ..Default::default()
                })
            }
            TokKind::LBrace => {
                self.next_tok();
                if self.at(TokKind::RBrace) {
                    self.next_tok();
                    return Ok(Expr {
                        kind: "dict".to_string(),
                        span: t.span,
                        value: ExprValue::None,
                        ..Default::default()
                    });
                }
                let first = self.parse_expr(0)?;
                if self.eat(TokKind::Colon).is_some() {
                    let v = self.parse_expr(0)?;
                    let mut pairs: Vec<ExprItem> =
                        vec![ExprItem::Pair(Box::new(first), Box::new(v))];
                    while self.eat(TokKind::RBrace).is_none() {
                        self.expect(TokKind::Comma, "")?;
                        let k = self.parse_expr(0)?;
                        self.expect(TokKind::Colon, "")?;
                        let v = self.parse_expr(0)?;
                        pairs.push(ExprItem::Pair(Box::new(k), Box::new(v)));
                    }
                    Ok(Expr {
                        kind: "dict".to_string(),
                        span: t.span,
                        value: ExprValue::None,
                        items: pairs,
                        ..Default::default()
                    })
                } else {
                    let mut items: Vec<ExprItem> = vec![ExprItem::Expr(first)];
                    while self.eat(TokKind::RBrace).is_none() {
                        self.expect(TokKind::Comma, "")?;
                        items.push(ExprItem::Expr(self.parse_expr(0)?));
                    }
                    Ok(Expr {
                        kind: "setlit".to_string(),
                        span: t.span,
                        value: ExprValue::None,
                        items,
                        ..Default::default()
                    })
                }
            }
            TokKind::Pipe => {
                self.next_tok();
                let mut params: Vec<Param> = Vec::new();
                if !self.at(TokKind::Pipe) {
                    loop {
                        let mut own = String::new();
                        if self.at(TokKind::Tilde) {
                            self.next_tok();
                            own = "~".to_string();
                        } else if self.at_ident("own") {
                            self.next_tok();
                            own = "own".to_string();
                        }
                        let ntok = self.expect(TokKind::Ident, "lambda parameter")?;
                        let ty = if self.eat(TokKind::Colon).is_some() {
                            Some(self.parse_type()?)
                        } else {
                            None
                        };
                        params.push(Param {
                            name: expect_str_value(&ntok),
                            ty,
                            own,
                            attrs: Vec::new(),
                            span: ntok.span,
                        });
                        if !self.eat(TokKind::Comma).is_some() {
                            break;
                        }
                    }
                }
                self.expect(TokKind::Pipe, "closing '|' of lambda")?;
                let body = self.parse_expr(0)?;
                Ok(Expr {
                    kind: "lambda".to_string(),
                    span: t.span,
                    value: ExprValue::None,
                    params,
                    body: Some(Box::new(body)),
                    ..Default::default()
                })
            }
            TokKind::Ident => {
                self.next_tok();
                let word = expect_str_value(&t);
                match word.as_str() {
                    "true" => Ok(Expr::new("bool", t.span, ExprValue::Bool(true))),
                    "false" => Ok(Expr::new("bool", t.span, ExprValue::Bool(false))),
                    "None" => Ok(Expr::new("none", t.span, ExprValue::None)),
                    "par" if self.at(TokKind::LBracket) => {
                        self.next_tok();
                        let mut branches: Vec<ExprItem> = Vec::new();
                        if !self.at(TokKind::RBracket) {
                            loop {
                                branches.push(ExprItem::Expr(self.parse_expr(0)?));
                                if self.eat(TokKind::RBracket).is_some() {
                                    break;
                                }
                                self.expect(TokKind::Comma, "',' between par branches")?;
                            }
                        } else {
                            self.next_tok();
                        }
                        Ok(Expr {
                            kind: "par".to_string(),
                            span: t.span,
                            value: ExprValue::None,
                            items: branches,
                            ..Default::default()
                        })
                    }
                    "old" if self.at(TokKind::LParen) => {
                        let args = self.parse_call_args()?;
                        let items: Vec<ExprItem> = args.into_iter().map(ExprItem::Expr).collect();
                        Ok(Expr {
                            kind: "old".to_string(),
                            span: t.span,
                            value: ExprValue::Name(word),
                            items,
                            ..Default::default()
                        })
                    }
                    _ => Ok(Expr::new("var", t.span, ExprValue::Name(word))),
                }
            }
            _ => Err(ParseError::new(
                "E013",
                format!(
                    "expected expression, found {} {}",
                    t.kind.name(),
                    py_repr_value(&t.value)
                ),
                t.span,
            )),
        }
    }
}

pub fn parse_source(src: &str, module: &str, path: &str) -> Result<FileAst, SourceError> {
    let toks = lex(src)?;
    Parser::new(toks)
        .parse_file(module, path)
        .map_err(SourceError::Parse)
}
