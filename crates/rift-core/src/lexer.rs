//! Deterministic indentation lexer (docs/rust-port.md §3.1) — transcription
//! of `lexer.py`. 2-space indentation is significant (INDENT/DEDENT
//! tokens); tabs are rejected (E002). All spans are UTF-8 byte offsets.

use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenValue {
    Str(String),
    Int(i128),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokKind {
    Ident,
    Int,
    Float,
    Str,
    // hard keywords (20)
    KwFn,
    KwLet,
    KwMut,
    KwType,
    KwEnum,
    KwIf,
    KwElse,
    KwFor,
    KwIn,
    KwMatch,
    KwRet,
    KwUse,
    KwPub,
    KwTest,
    KwProp,
    KwReq,
    KwEns,
    KwWith,
    KwAs,
    KwAwait,
    // structural
    Indent,
    Dedent,
    Newline,
    Eof,
    // multi-char operators
    Arrow,
    EqEq,
    BangEq,
    LtEq,
    GtEq,
    DotDotEq,
    DotDot,
    // single-char operators / punctuation
    Colon,
    Comma,
    Dot,
    Pipe,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    At,
    Bang,
    Question,
    Tilde,
    Slash,
    Eq,
    Lt,
    Gt,
    Plus,
    Minus,
    Star,
    Percent,
    Amp,
    Caret,
}

impl TokKind {
    /// Exact Python token-kind string (diagnostics name these).
    pub fn name(self) -> &'static str {
        use TokKind::*;
        match self {
            Ident => "Ident",
            Int => "Int",
            Float => "Float",
            Str => "Str",
            KwFn => "KwFn",
            KwLet => "KwLet",
            KwMut => "KwMut",
            KwType => "KwType",
            KwEnum => "KwEnum",
            KwIf => "KwIf",
            KwElse => "KwElse",
            KwFor => "KwFor",
            KwIn => "KwIn",
            KwMatch => "KwMatch",
            KwRet => "KwRet",
            KwUse => "KwUse",
            KwPub => "KwPub",
            KwTest => "KwTest",
            KwProp => "KwProp",
            KwReq => "KwReq",
            KwEns => "KwEns",
            KwWith => "KwWith",
            KwAs => "KwAs",
            KwAwait => "KwAwait",
            Indent => "Indent",
            Dedent => "Dedent",
            Newline => "Newline",
            Eof => "Eof",
            Arrow => "Arrow",
            EqEq => "EqEq",
            BangEq => "BangEq",
            LtEq => "LtEq",
            GtEq => "GtEq",
            DotDotEq => "DotDotEq",
            DotDot => "DotDot",
            Colon => "Colon",
            Comma => "Comma",
            Dot => "Dot",
            Pipe => "Pipe",
            LParen => "LParen",
            RParen => "RParen",
            LBracket => "LBracket",
            RBracket => "RBracket",
            LBrace => "LBrace",
            RBrace => "RBrace",
            At => "At",
            Bang => "Bang",
            Question => "Question",
            Tilde => "Tilde",
            Slash => "Slash",
            Eq => "Eq",
            Lt => "Lt",
            Gt => "Gt",
            Plus => "Plus",
            Minus => "Minus",
            Star => "Star",
            Percent => "Percent",
            Amp => "Amp",
            Caret => "Caret",
        }
    }

    pub fn from_name(name: &str) -> Option<TokKind> {
        use TokKind::*;
        Some(match name {
            "Ident" => Ident,
            "Int" => Int,
            "Float" => Float,
            "Str" => Str,
            "KwFn" => KwFn,
            "KwLet" => KwLet,
            "KwMut" => KwMut,
            "KwType" => KwType,
            "KwEnum" => KwEnum,
            "KwIf" => KwIf,
            "KwElse" => KwElse,
            "KwFor" => KwFor,
            "KwIn" => KwIn,
            "KwMatch" => KwMatch,
            "KwRet" => KwRet,
            "KwUse" => KwUse,
            "KwPub" => KwPub,
            "KwTest" => KwTest,
            "KwProp" => KwProp,
            "KwReq" => KwReq,
            "KwEns" => KwEns,
            "KwWith" => KwWith,
            "KwAs" => KwAs,
            "KwAwait" => KwAwait,
            "Indent" => Indent,
            "Dedent" => Dedent,
            "Newline" => Newline,
            "Eof" => Eof,
            "Arrow" => Arrow,
            "EqEq" => EqEq,
            "BangEq" => BangEq,
            "LtEq" => LtEq,
            "GtEq" => GtEq,
            "DotDotEq" => DotDotEq,
            "DotDot" => DotDot,
            "Colon" => Colon,
            "Comma" => Comma,
            "Dot" => Dot,
            "Pipe" => Pipe,
            "LParen" => LParen,
            "RParen" => RParen,
            "LBracket" => LBracket,
            "RBracket" => RBracket,
            "LBrace" => LBrace,
            "RBrace" => RBrace,
            "At" => At,
            "Bang" => Bang,
            "Question" => Question,
            "Tilde" => Tilde,
            "Slash" => Slash,
            "Eq" => Eq,
            "Lt" => Lt,
            "Gt" => Gt,
            "Plus" => Plus,
            "Minus" => Minus,
            "Star" => Star,
            "Percent" => Percent,
            "Amp" => Amp,
            "Caret" => Caret,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokKind,
    pub value: Option<TokenValue>,
    pub span: Span,
}

impl Token {
    pub fn new(kind: TokKind, value: Option<TokenValue>, span: Span) -> Self {
        Token { kind, value, span }
    }

    pub fn ident(&self) -> Option<&str> {
        match (&self.kind, &self.value) {
            (TokKind::Ident, Some(TokenValue::Str(s))) => Some(s),
            _ => None,
        }
    }

    pub fn int_value(&self) -> Option<i128> {
        match &self.value {
            Some(TokenValue::Int(i)) => Some(*i),
            _ => None,
        }
    }

    pub fn str_value(&self) -> Option<&str> {
        match &self.value {
            Some(TokenValue::Str(s)) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LexError {
    pub code: String,
    pub msg: String,
    pub span: Span,
}

impl LexError {
    pub fn new(code: &str, msg: String, span: Span) -> Self {
        LexError {
            code: code.to_string(),
            msg,
            span,
        }
    }
}

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}
impl std::error::Error for LexError {}

/// Python `repr(str)` — used inside lexer/parser error messages
/// (`found Ident 'foo'`, `unexpected character 'â'`). Quote choice and
/// escapes mirror CPython; printability is approximated with std
/// Unicode tables (exact for ASCII and ordinary printable text).
pub fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        if c == quote {
            out.push('\\');
            out.push(c);
        } else if c == '\\' {
            out.push_str("\\\\");
        } else if c == '\n' {
            out.push_str("\\n");
        } else if c == '\r' {
            out.push_str("\\r");
        } else if c == '\t' {
            out.push_str("\\t");
        } else if py_printable(c) {
            out.push(c);
        } else {
            let cp = c as u32;
            if cp < 0x100 {
                out.push_str(&format!("\\x{:02x}", cp));
            } else if cp < 0x10000 {
                out.push_str(&format!("\\u{:04x}", cp));
            } else {
                out.push_str(&format!("\\U{:08x}", cp));
            }
        }
    }
    out.push(quote);
    out
}

fn py_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    true
}

/// Python `repr(token.value)` for error messages and the golden corpus.
pub fn py_repr_value(v: &Option<TokenValue>) -> String {
    match v {
        None => "None".to_string(),
        Some(TokenValue::Int(i)) => i.to_string(),
        Some(TokenValue::Str(s)) => py_repr_str(s),
    }
}

fn hard_keyword(word: &str) -> Option<TokKind> {
    use TokKind::*;
    Some(match word {
        "fn" => KwFn,
        "let" => KwLet,
        "mut" => KwMut,
        "type" => KwType,
        "enum" => KwEnum,
        "if" => KwIf,
        "else" => KwElse,
        "for" => KwFor,
        "in" => KwIn,
        "match" => KwMatch,
        "ret" => KwRet,
        "use" => KwUse,
        "pub" => KwPub,
        "test" => KwTest,
        "prop" => KwProp,
        "req" => KwReq,
        "ens" => KwEns,
        "with" => KwWith,
        "as" => KwAs,
        "await" => KwAwait,
        _ => return None,
    })
}

const MULTI: &[(&[u8], TokKind)] = &[
    (b"->", TokKind::Arrow),
    (b"==", TokKind::EqEq),
    (b"!=", TokKind::BangEq),
    (b"<=", TokKind::LtEq),
    (b">=", TokKind::GtEq),
    (b"..=", TokKind::DotDotEq),
    (b"..", TokKind::DotDot),
];

fn single_kind(c: u8) -> Option<TokKind> {
    use TokKind::*;
    Some(match c {
        0x3A => Colon,
        0x2C => Comma,
        0x2E => Dot,
        0x7C => Pipe,
        0x28 => LParen,
        0x29 => RParen,
        0x5B => LBracket,
        0x5D => RBracket,
        0x7B => LBrace,
        0x7D => RBrace,
        0x40 => At,
        0x21 => Bang,
        0x3F => Question,
        0x7E => Tilde,
        0x2F => Slash,
        0x3D => Eq,
        0x3C => Lt,
        0x3E => Gt,
        0x2B => Plus,
        0x2D => Minus,
        0x2A => Star,
        0x25 => Percent,
        0x26 => Amp,
        0x5E => Caret,
        _ => return None,
    })
}

fn utf8_len(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if (0xC0..0xE0).contains(&lead) {
        2
    } else if lead < 0xF0 {
        3
    } else {
        4
    }
}

pub fn lex(src: &str) -> Result<Vec<Token>, LexError> {
    let b = src.as_bytes();
    let n = b.len();
    let mut toks: Vec<Token> = Vec::new();
    let mut stack: Vec<usize> = vec![0];
    let mut i: usize = 0;
    let mut line: u32 = 1;
    let mut line_start: usize = 0;
    let mut at_start = true;
    let mut depth: i64 = 0;

    let span = |s: usize, e: usize, ln: u32, ls: usize| Span {
        start: s as u32,
        end: e as u32,
        line: ln,
        col: (s - ls + 1) as u32,
    };

    while i < n {
        if at_start && depth == 0 {
            let mut spaces: usize = 0;
            while i < n && b[i] == 0x20 {
                spaces += 1;
                i += 1;
            }
            if i < n && b[i] == 0x09 {
                return Err(LexError::new(
                    "E002",
                    "tabs forbidden; use 2-space indentation".to_string(),
                    span(i, i + 1, line, line_start),
                ));
            }
            if i < n && matches!(b[i], 0x0A | 0x0D | 0x23) {
                if b[i] == 0x23 {
                    while i < n && b[i] != 0x0A {
                        i += 1;
                    }
                }
                if i < n && b[i] == 0x0D {
                    i += 1;
                }
                if i < n && b[i] == 0x0A {
                    i += 1;
                    line += 1;
                    line_start = i;
                }
                continue;
            }
            if i >= n {
                break;
            }
            let cur = *stack.last().unwrap();
            let sp = Span {
                start: line_start as u32,
                end: i as u32,
                line,
                col: 1,
            };
            if spaces > cur {
                if (spaces - cur) % 2 != 0 {
                    return Err(LexError::new(
                        "E003",
                        "indentation must increase by multiples of 2 spaces".to_string(),
                        sp,
                    ));
                }
                stack.push(spaces);
                toks.push(Token::new(TokKind::Indent, None, sp));
            } else {
                while spaces < *stack.last().unwrap() {
                    stack.pop();
                    toks.push(Token::new(TokKind::Dedent, None, sp));
                }
                if spaces != *stack.last().unwrap() {
                    return Err(LexError::new("E004", "inconsistent dedent level".to_string(), sp));
                }
            }
            at_start = false;
        }

        let start = i;
        let (col_line, col_ls) = (line, line_start);
        let c = b[i];

        if c == 0x20 || c == 0x0D {
            i += 1;
            continue;
        }
        if c == 0x09 {
            return Err(LexError::new(
                "E002",
                "tabs forbidden; use 2-space indentation".to_string(),
                span(start, start + 1, line, line_start),
            ));
        }
        if c == 0x0A {
            if depth == 0 {
                toks.push(Token::new(TokKind::Newline, None, span(start, i + 1, line, line_start)));
                at_start = true;
            }
            i += 1;
            line += 1;
            line_start = i;
            continue;
        }
        if c == 0x23 {
            while i < n && b[i] != 0x0A {
                i += 1;
            }
            continue;
        }

        if c == 0x22 {
            let triple = i + 2 < n && b[i + 1] == 0x22 && b[i + 2] == 0x22;
            let val: String;
            if triple {
                let mut close: Option<usize> = None;
                let mut j = i + 3;
                while j + 2 < n + 1 && j + 3 <= n {
                    if &b[j..j + 3] == b"\"\"\"" {
                        close = Some(j);
                        break;
                    }
                    j += 1;
                }
                let close = match close {
                    Some(c) => c,
                    None => {
                        return Err(LexError::new(
                            "E005",
                            "unterminated string literal".to_string(),
                            span(start, n, line, line_start),
                        ))
                    }
                };
                val = src[i + 3..close].to_string();
                line += val.matches('\n').count() as u32;
                i = close + 3;
                line_start = b[..i].iter().rposition(|&x| x == 0x0A).map(|p| p + 1).unwrap_or(0);
            } else {
                i += 1;
                let mut chars = String::new();
                let mut closed = false;
                while i < n {
                    let ch = b[i];
                    if ch == 0x5C && i + 1 < n {
                        let esc = b[i + 1];
                        chars.push(match esc {
                            0x6E => '\n',
                            0x74 => '\t',
                            0x72 => '\r',
                            0x22 => '"',
                            0x5C => '\\',
                            other => other as char,
                        });
                        i += 2;
                    } else if ch == 0x22 {
                        i += 1;
                        closed = true;
                        break;
                    } else if ch == 0x0A {
                        break;
                    } else {
                        let clen = utf8_len(ch).min(n - i);
                        match std::str::from_utf8(&b[i..i + clen]) {
                            Ok(s) => chars.push_str(s),
                            Err(_) => chars.push_str(&String::from_utf8_lossy(&b[i..i + clen])),
                        }
                        i += clen;
                    }
                }
                if !closed {
                    return Err(LexError::new(
                        "E005",
                        "unterminated string literal".to_string(),
                        span(start, i, line, line_start),
                    ));
                }
                val = chars;
            }
            toks.push(Token::new(
                TokKind::Str,
                Some(TokenValue::Str(val)),
                span(start, i, col_line, col_ls),
            ));
            continue;
        }

        if (0x30..=0x39).contains(&c) {
            while i < n && ((0x30..=0x39).contains(&b[i]) || b[i] == 0x5F) {
                i += 1;
            }
            let mut is_float = false;
            if i + 1 < n && b[i] == 0x2E && (0x30..=0x39).contains(&b[i + 1]) {
                is_float = true;
                i += 1;
                while i < n && ((0x30..=0x39).contains(&b[i]) || b[i] == 0x5F) {
                    i += 1;
                }
            }
            let raw: String = src[start..i].chars().filter(|&ch| ch != '_').collect();
            if is_float {
                toks.push(Token::new(
                    TokKind::Float,
                    Some(TokenValue::Str(raw)),
                    span(start, i, col_line, col_ls),
                ));
            } else {
                let mut v: u128 = 0;
                let mut overflow = false;
                for ch in raw.bytes() {
                    let d = (ch - b'0') as u128;
                    match v.checked_mul(10).and_then(|x| x.checked_add(d)) {
                        Some(x) => v = x,
                        None => {
                            overflow = true;
                            break;
                        }
                    }
                }
                if overflow || v > u64::MAX as u128 {
                    return Err(LexError::new(
                        "E006",
                        "integer literal overflow".to_string(),
                        span(start, i, col_line, col_ls),
                    ));
                }
                toks.push(Token::new(
                    TokKind::Int,
                    Some(TokenValue::Int(v as i128)),
                    span(start, i, col_line, col_ls),
                ));
            }
            continue;
        }

        if c.is_ascii_alphabetic() || c == 0x5F {
            while i < n && (b[i].is_ascii_alphanumeric() || b[i] == 0x5F) {
                i += 1;
            }
            let word = &src[start..i];
            match hard_keyword(word) {
                Some(kind) => toks.push(Token::new(kind, None, span(start, i, col_line, col_ls))),
                None => toks.push(Token::new(
                    TokKind::Ident,
                    Some(TokenValue::Str(word.to_string())),
                    span(start, i, col_line, col_ls),
                )),
            }
            continue;
        }

        let mut matched = false;
        for (mb, mk) in MULTI {
            if b[i..].starts_with(mb) {
                toks.push(Token::new(*mk, None, span(start, i + mb.len(), col_line, col_ls)));
                i += mb.len();
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        let kind = match single_kind(c) {
            Some(k) => k,
            None => {
                return Err(LexError::new(
                    "E001",
                    format!("unexpected character {}", py_repr_str(&(c as char).to_string())),
                    span(start, start + 1, line, line_start),
                ))
            }
        };
        match kind {
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
            TokKind::RParen | TokKind::RBracket | TokKind::RBrace => depth = (depth - 1).max(0),
            _ => {}
        }
        toks.push(Token::new(kind, None, span(start, i + 1, col_line, col_ls)));
        i += 1;
    }

    let eof = Span {
        start: i as u32,
        end: i as u32,
        line,
        col: 1,
    };
    if matches!(toks.last().map(|t| t.kind), Some(k) if k != TokKind::Newline && k != TokKind::Dedent) {
        toks.push(Token::new(TokKind::Newline, None, eof));
    }
    while stack.len() > 1 {
        stack.pop();
        toks.push(Token::new(TokKind::Dedent, None, eof));
    }
    toks.push(Token::new(TokKind::Eof, None, eof));
    Ok(toks)
}
