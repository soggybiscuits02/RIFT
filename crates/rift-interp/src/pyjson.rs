//! CPython-compatible `json.loads` for `json.decode` parity:
//! same value grammar (including Infinity/NaN constants and the
//! regex number token) and same error texts/positions as CPython's
//! scanner: "Expecting value", "Expecting ':' delimiter", etc.

use rift_core::json::Json;

pub struct PyJsonParser {
    chars: Vec<char>,
    pos: usize,
}

fn line_col(chars: &[char], pos: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut last_nl: i64 = -1;
    for (i, c) in chars.iter().enumerate() {
        if i >= pos {
            break;
        }
        if *c == '\n' {
            line += 1;
            last_nl = i as i64;
        }
    }
    let col = (pos as i64 - last_nl) as usize;
    (line, col)
}

impl PyJsonParser {
    pub fn new(text: &str) -> Self {
        PyJsonParser {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    fn err(&self, msg: &str, pos: usize) -> String {
        let (line, col) = line_col(&self.chars, pos);
        format!("{}: line {} column {} (char {})", msg, line, col, pos)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    pub fn parse_top(&mut self) -> Result<Json, String> {
        self.skip_ws();
        let v = self.value()?;
        self.skip_ws();
        if self.pos != self.chars.len() {
            return Err(self.err("Extra data", self.pos));
        }
        Ok(v)
    }

    fn starts_with(&self, s: &str) -> bool {
        let sc: Vec<char> = s.chars().collect();
        self.chars.len() >= self.pos + sc.len()
            && self.chars[self.pos..self.pos + sc.len()] == sc[..]
    }

    fn value(&mut self) -> Result<Json, String> {
        let start = self.pos;
        match self.peek() {
            Some('"') => Ok(Json::Str(self.string()?)),
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some('-') => {
                if self.starts_with("-Infinity") {
                    self.pos += 9;
                    return Ok(Json::Float(f64::NEG_INFINITY));
                }
                self.number(start)
            }
            Some(c) if c.is_ascii_digit() => self.number(start),
            Some('t') => {
                if self.starts_with("true") {
                    self.pos += 4;
                    Ok(Json::Bool(true))
                } else {
                    Err(self.err("Expecting value", start))
                }
            }
            Some('f') => {
                if self.starts_with("false") {
                    self.pos += 5;
                    Ok(Json::Bool(false))
                } else {
                    Err(self.err("Expecting value", start))
                }
            }
            Some('n') => {
                if self.starts_with("null") {
                    self.pos += 4;
                    Ok(Json::Null)
                } else {
                    Err(self.err("Expecting value", start))
                }
            }
            Some('I') => {
                if self.starts_with("Infinity") {
                    self.pos += 8;
                    Ok(Json::Float(f64::INFINITY))
                } else {
                    Err(self.err("Expecting value", start))
                }
            }
            Some('N') => {
                if self.starts_with("NaN") {
                    self.pos += 3;
                    Ok(Json::Float(f64::NAN))
                } else {
                    Err(self.err("Expecting value", start))
                }
            }
            _ => Err(self.err("Expecting value", start)),
        }
    }

    fn object(&mut self) -> Result<Json, String> {
        self.pos += 1; // '{'
        let mut pairs: Vec<(String, Json)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Ok(Json::Object(pairs));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(self.err(
                    "Expecting property name enclosed in double quotes",
                    self.pos,
                ));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(self.err("Expecting ':' delimiter", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            let val = self.value()?;
            if let Some(e) = pairs.iter_mut().find(|(k, _)| *k == key) {
                e.1 = val;
            } else {
                pairs.push((key, val));
            }
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some('}') => {
                    self.pos += 1;
                    return Ok(Json::Object(pairs));
                }
                _ => return Err(self.err("Expecting ',' delimiter", self.pos)),
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            let v = self.value()?;
            items.push(v);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                    self.skip_ws();
                }
                Some(']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(self.err("Expecting ',' delimiter", self.pos)),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.pos += 1; // opening quote
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(self.err("Unterminated string starting at", start)),
                Some('"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some('\\') => {
                    let esc_pos = self.pos;
                    self.pos += 1;
                    match self.peek() {
                        None => return Err(self.err("Unterminated string starting at", start)),
                        Some(e) => {
                            self.pos += 1;
                            match e {
                                '"' => out.push('"'),
                                '\\' => out.push('\\'),
                                '/' => out.push('/'),
                                'b' => out.push('\u{0008}'),
                                'f' => out.push('\u{000c}'),
                                'n' => out.push('\n'),
                                'r' => out.push('\r'),
                                't' => out.push('\t'),
                                'u' => {
                                    let cp = self.hex4(esc_pos, start)?;
                                    if (0xD800..0xDC00).contains(&cp) {
                                        // possible surrogate pair
                                        if self.peek() == Some('\\')
                                            && self.chars.get(self.pos + 1) == Some(&'u')
                                        {
                                            let save = self.pos;
                                            self.pos += 2;
                                            match self.hex4(esc_pos, start) {
                                                Ok(cp2) if (0xDC00..0xE000).contains(&cp2) => {
                                                    let c = 0x10000
                                                        + (((cp - 0xD800) as u32) << 10)
                                                        + ((cp2 - 0xDC00) as u32);
                                                    out.push(char::from_u32(c).unwrap_or('\u{fffd}'));
                                                }
                                                Ok(cp2) => {
                                                    out.push(char::from_u32(cp as u32)
                                                        .unwrap_or('\u{fffd}'));
                                                    out.push(char::from_u32(cp2 as u32)
                                                        .unwrap_or('\u{fffd}'));
                                                }
                                                Err(_) => {
                                                    self.pos = save + 2;
                                                    out.push(char::from_u32(cp as u32)
                                                        .unwrap_or('\u{fffd}'));
                                                }
                                            }
                                        } else {
                                            out.push(char::from_u32(cp as u32)
                                                .unwrap_or('\u{fffd}'));
                                        }
                                    } else {
                                        out.push(char::from_u32(cp as u32).unwrap_or('\u{fffd}'));
                                    }
                                }
                                _ => return Err(self.err("Invalid \\escape", esc_pos)),
                            }
                        }
                    }
                }
                Some(c) if (c as u32) < 0x20 => {
                    return Err(self.err("Invalid control character at", self.pos))
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn hex4(&mut self, esc_pos: usize, start: usize) -> Result<u32, String> {
        let mut v: u32 = 0;
        for _ in 0..4 {
            match self.peek() {
                None => return Err(self.err("Unterminated string starting at", start)),
                Some(c) => {
                    match c.to_digit(16) {
                        Some(d) => {
                            v = v * 16 + d;
                            self.pos += 1;
                        }
                        None => return Err(self.err("Invalid \\uXXXX escape", esc_pos)),
                    }
                }
            }
        }
        Ok(v)
    }

    fn number(&mut self, start: usize) -> Result<Json, String> {
        // CPython NUMBER_RE: -?(0|[1-9]\d*)(\.\d+)?([eE][-+]?\d+)?
        let mut i = self.pos;
        if self.chars.get(i) == Some(&'-') {
            i += 1;
        }
        let int_start = i;
        match self.chars.get(i) {
            Some('0') => {
                i += 1;
            }
            Some(c) if ('1'..='9').contains(c) => {
                while matches!(self.chars.get(i), Some(c) if c.is_ascii_digit()) {
                    i += 1;
                }
            }
            _ => return Err(self.err("Expecting value", start)),
        }
        let _ = int_start;
        let mut is_float = false;
        if self.chars.get(i) == Some(&'.') {
            let mut j = i + 1;
            if matches!(self.chars.get(j), Some(c) if c.is_ascii_digit()) {
                is_float = true;
                while matches!(self.chars.get(j), Some(c) if c.is_ascii_digit()) {
                    j += 1;
                }
                i = j;
            }
        }
        if matches!(self.chars.get(i), Some('e' | 'E')) {
            let mut j = i + 1;
            if matches!(self.chars.get(j), Some('+' | '-')) {
                j += 1;
            }
            if matches!(self.chars.get(j), Some(c) if c.is_ascii_digit()) {
                is_float = true;
                while matches!(self.chars.get(j), Some(c) if c.is_ascii_digit()) {
                    j += 1;
                }
                i = j;
            }
        }
        let text: String = self.chars[start..i].iter().collect();
        self.pos = i;
        if is_float {
            Ok(Json::Float(text.parse::<f64>().unwrap_or(f64::INFINITY)))
        } else {
            // Python int: arbitrary precision; saturate into i128.
            let neg = text.starts_with('-');
            let digits = text.trim_start_matches('-');
            let mut v: i128 = 0;
            let mut sat = false;
            for c in digits.chars() {
                let d = c as i128 - '0' as i128;
                match v.checked_mul(10).and_then(|x| x.checked_add(d)) {
                    Some(nv) => v = nv,
                    None => {
                        sat = true;
                        break;
                    }
                }
            }
            if sat {
                v = i128::MAX;
            }
            Ok(Json::Int(if neg { -v } else { v }))
        }
    }
}

pub fn py_json_loads(text: &str) -> Result<Json, String> {
    PyJsonParser::new(text).parse_top()
}
