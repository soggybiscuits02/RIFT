//! Minimal JSON value, parser and Python-compatible writer.
//!
//! Replaces serde_json (docs/rust-port.md §3.8.3) with an in-tree equivalent so
//! the crate stays zero-dependency: the daemon socket protocol, MCP
//! transport, NDJSON diagnostics and the AST shadow-diff projection all
//! speak JSON, and the writer mirrors Python `json.dumps` formatting —
//! compact separators, Python `repr`-style floats, and both
//! `ensure_ascii` modes (diagnostics use `False`, the daemon/MCP outer
//! envelope uses the Python default `True`). JSON text produced here is
//! a transport/test artifact only; it is never hashed (§3.8.1).

use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    /// Insertion-ordered keys, like a Python dict.
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Integer view: Int passes through, Float truncates (client args).
    pub fn as_int(&self) -> Option<i128> {
        match self {
            Json::Int(i) => Some(*i),
            Json::Float(f) if f.is_finite() => Some(*f as i128),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "bool",
            Json::Int(_) => "int",
            Json::Float(_) => "float",
            Json::Str(_) => "str",
            Json::Array(_) => "array",
            Json::Object(_) => "object",
        }
    }
}

/// Structural equality like Python `dict`/`list` equality: object key
/// order ignored, floats compared by value.
pub fn json_equal(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Null, Json::Null) => true,
        (Json::Bool(x), Json::Bool(y)) => x == y,
        (Json::Int(x), Json::Int(y)) => x == y,
        (Json::Float(x), Json::Float(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Json::Int(x), Json::Float(y)) | (Json::Float(y), Json::Int(x)) => {
            y.is_finite() && (*y as i128) as f64 == *y && (*y as i128) == *x
        }
        (Json::Str(x), Json::Str(y)) => x == y,
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| json_equal(p, q))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| match y.iter().find(|(k2, _)| k2 == k) {
                    Some((_, v2)) => json_equal(v, v2),
                    None => false,
                })
        }
        _ => false,
    }
}

/// Python `repr(float)` — shortest round-trip decimal, fixed notation
/// for decimal exponents in [-4, 16), scientific `d.dddde±XX` outside
/// it (sign always, at least two exponent digits, no trailing `.0`).
pub fn py_float_repr(v: f64) -> String {
    if v.is_nan() {
        return "nan".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    let sign = if v < 0.0 { "-" } else { "" };
    // Rust's LowerExp yields the shortest mantissa digits (std Ryu/Grisu):
    // forms like "1.2345e6", "1e-5", "-2.5e-10".
    let sci = format!("{:e}", v.abs());
    let (mant, exp_s) = sci.split_once('e').expect("LowerExp has e");
    let exp10: i32 = exp_s.parse().expect("exponent");
    let mut digits: String = mant.chars().filter(|c| *c != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if (-4..16).contains(&exp10) {
        let d = digits.as_bytes();
        if exp10 >= 0 {
            let int_len = (exp10 + 1) as usize;
            let (int_part, frac_part) = if d.len() > int_len {
                (
                    String::from_utf8_lossy(&d[..int_len]).into_owned(),
                    String::from_utf8_lossy(&d[int_len..]).into_owned(),
                )
            } else {
                let mut s = digits.clone();
                while s.len() < int_len {
                    s.push('0');
                }
                (s, String::new())
            };
            let frac = if frac_part.is_empty() { "0" } else { &frac_part };
            format!("{}{}.{}", sign, int_part, frac)
        } else {
            let zeros = "0".repeat((-exp10 - 1) as usize);
            format!("{}0.{}{}", sign, zeros, digits)
        }
    } else {
        let mant_out = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits.clone()
        };
        let esign = if exp10 < 0 { "-" } else { "+" };
        format!("{}{}e{}{:02}", sign, mant_out, esign, exp10.abs())
    }
}

fn escape_string_into(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python `json.dumps(s, ensure_ascii=...)` for a bare string.
pub fn dumps_str(s: &str, ensure_ascii: bool) -> String {
    let mut out = String::new();
    escape_string_into(&mut out, s, ensure_ascii);
    out
}

impl Json {
    /// Python `json.dumps(..., separators=(",", ":"))` compact form.
    pub fn dumps(&self, ensure_ascii: bool) -> String {
        let mut out = String::new();
        self.write_into(&mut out, ensure_ascii);
        out
    }

    fn write_into(&self, out: &mut String, ensure_ascii: bool) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => {
                let _ = write!(out, "{}", i);
            }
            Json::Float(f) => {
                if f.is_nan() {
                    out.push_str("NaN");
                } else if f.is_infinite() {
                    out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" });
                } else {
                    out.push_str(&py_float_repr(*f));
                }
            }
            Json::Str(s) => escape_string_into(out, s, ensure_ascii),
            Json::Array(items) => {
                out.push('[');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    it.write_into(out, ensure_ascii);
                }
                out.push(']');
            }
            Json::Object(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    escape_string_into(out, k, ensure_ascii);
                    out.push(':');
                    v.write_into(out, ensure_ascii);
                }
                out.push('}');
            }
        }
    }

    pub fn parse(text: &str) -> Result<Json, String> {
        let bytes: Vec<char> = text.chars().collect();
        let mut p = Parser { chars: &bytes, pos: 0 };
        p.skip_ws();
        let v = p.value()?;
        p.skip_ws();
        if p.pos != bytes.len() {
            return Err(format!("trailing characters at {}", p.pos));
        }
        Ok(v)
    }
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                let mut pairs = Vec::new();
                self.skip_ws();
                if self.peek() == Some('}') {
                    self.pos += 1;
                    return Ok(Json::Object(pairs));
                }
                loop {
                    self.skip_ws();
                    let key = match self.value()? {
                        Json::Str(s) => s,
                        _ => return Err("object key must be a string".into()),
                    };
                    self.skip_ws();
                    if self.peek() != Some(':') {
                        return Err("expected ':' in object".into());
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let v = self.value()?;
                    pairs.push((key, v));
                    self.skip_ws();
                    match self.peek() {
                        Some(',') => self.pos += 1,
                        Some('}') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err("expected ',' or '}' in object".into()),
                    }
                }
                Ok(Json::Object(pairs))
            }
            Some('[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(']') {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                loop {
                    self.skip_ws();
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.peek() {
                        Some(',') => self.pos += 1,
                        Some(']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err("expected ',' or ']' in array".into()),
                    }
                }
                Ok(Json::Array(items))
            }
            Some('"') => Ok(Json::Str(self.string()?)),
            Some('t') => self.literal("true", Json::Bool(true)),
            Some('f') => self.literal("false", Json::Bool(false)),
            Some('n') => self.literal("null", Json::Null),
            Some('N') => self.literal("NaN", Json::Float(f64::NAN)),
            Some('I') => self.literal("Infinity", Json::Float(f64::INFINITY)),
            Some('-') => {
                // -Infinity or a number
                if self.chars[self.pos..].starts_with(&['-', 'I']) {
                    self.literal("-Infinity", Json::Float(f64::NEG_INFINITY))
                } else {
                    self.number()
                }
            }
            Some(c) if c.is_ascii_digit() => self.number(),
            other => Err(format!("unexpected character {:?}", other)),
        }
    }

    fn literal(&mut self, lit: &str, v: Json) -> Result<Json, String> {
        let lit_chars: Vec<char> = lit.chars().collect();
        if self.chars.len() >= self.pos + lit_chars.len()
            && self.chars[self.pos..self.pos + lit_chars.len()] == lit_chars[..]
        {
            self.pos += lit_chars.len();
            Ok(v)
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let mut v: u32 = 0;
        for _ in 0..4 {
            let c = self.peek().ok_or("unterminated \\u escape")?;
            self.pos += 1;
            let d = c.to_digit(16).ok_or("bad hex in \\u escape")?;
            v = v * 16 + d;
        }
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        // assumes current char is '"'
        self.pos += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or("unterminated string")?;
            self.pos += 1;
            match c {
                '"' => break,
                '\\' => {
                    let e = self.peek().ok_or("unterminated escape")?;
                    self.pos += 1;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{08}'),
                        'f' => out.push('\u{0c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let hi = self.hex4()?;
                            if (0xd800..0xdc00).contains(&hi)
                                && self.peek() == Some('\\')
                                && self.chars.get(self.pos + 1) == Some(&'u')
                            {
                                self.pos += 2;
                                let lo = self.hex4()?;
                                let cp = 0x10000 + ((hi - 0xd800) << 10) + (lo.wrapping_sub(0xdc00));
                                out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{fffd}'));
                            }
                        }
                        other => return Err(format!("invalid escape \\{}", other)),
                    }
                }
                c => out.push(c),
            }
        }
        Ok(out)
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.peek() == Some('.') {
            is_float = true;
            self.pos += 1;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        if is_float {
            text.parse::<f64>()
                .map(Json::Float)
                .map_err(|e| e.to_string())
        } else {
            match parse_i128(&text) {
                Some(i) => Ok(Json::Int(i)),
                None => text
                    .parse::<f64>()
                    .map(Json::Float)
                    .map_err(|e| e.to_string()),
            }
        }
    }
}

fn parse_i128(text: &str) -> Option<i128> {
    let (neg, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut v: i128 = 0;
    for c in digits.chars() {
        let d = c.to_digit(10)? as i128;
        v = v.checked_mul(10)?.checked_add(d)?;
    }
    Some(if neg { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_python_style() {
        let cases: &[(f64, &str)] = &[
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.5, "0.5"),
            (0.1, "0.1"),
            (100.0, "100.0"),
            (123456789.0, "123456789.0"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (1e20, "1e+20"),
            (0.0001, "0.0001"),
            (1e-5, "1e-05"),
            (2.5e-10, "2.5e-10"),
            (3.14159, "3.14159"),
            (-42.25, "-42.25"),
        ];
        for (v, want) in cases {
            assert_eq!(py_float_repr(*v), *want, "value {}", v);
        }
    }

    #[test]
    fn parse_and_write_roundtrip() {
        let text = r#"{"a":1,"b":[true,null,"x☃",1.5,1e+20],"c":{"d":-3}}"#;
        let v = Json::parse(text).unwrap();
        let out = v.dumps(false);
        let v2 = Json::parse(&out).unwrap();
        assert!(json_equal(&v, &v2));
        assert_eq!(v.get("a"), Some(&Json::Int(1)));
        // ascii mode escapes non-ASCII leaves
        assert!(v.dumps(true).contains("\\u2603"));
        assert!(v.dumps(false).contains('☃'));
    }
}


/// Python `repr()` of a string.
pub fn py_str_repr(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr()` of a JSON-shaped value (dicts/lists/numbers as
/// Python would print them in f-strings and exception messages).
pub fn py_repr_value(v: &Json) -> String {
    match v {
        Json::Null => "None".to_string(),
        Json::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => py_float_repr(*f),
        Json::Str(s) => py_str_repr(s),
        Json::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", inner.join(", "))
        }
        Json::Object(pairs) => {
            let inner: Vec<String> = pairs
                .iter()
                .map(|(k, val)| format!("{}: {}", py_str_repr(k), py_repr_value(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}
