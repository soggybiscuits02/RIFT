//! `rift migrate`, `rift import-ts`, `rift import-py` — Rust
//! transcriptions of `src/rift/migrate.py` (byte-identical output
//! on the documented subset; anything else becomes a
//! `# TODO(rift-import)` comment, never a guess).

use std::collections::HashSet;

// ------------------------------------------------------------------ migrate

fn word_subn(src: &str, old: &str, new: &str) -> (String, usize) {
    // re.subn(rf"\b{re.escape(old)}\b", new, src) -- \b is
    // Unicode-aware on str patterns (word char = alphanumeric|_).
    let is_w = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(src.len());
    let mut count = 0usize;
    let mut prev_w = false;
    let chars: Vec<(usize, char)> = src.char_indices().collect();
    let mut k = 0usize;
    while k < chars.len() {
        let (i, c) = chars[k];
        if src[i..].starts_with(old) {
            let after = src[i + old.len()..].chars().next();
            if !prev_w && !matches!(after, Some(a) if is_w(a)) {
                out.push_str(new);
                count += 1;
                // advance past `old` (len chars == old.chars().count())
                let n = old.chars().count();
                prev_w = old.chars().last().map(is_w).unwrap_or(false);
                k += n;
                continue;
            }
        }
        out.push(c);
        prev_w = is_w(c);
        k += 1;
    }
    (out, count)
}

pub fn migrate_source(src: &str, to_version: &str) -> (String, usize) {
    let rules: &[(&str, &str)] = match to_version {
        "0.2.0" => &[("println", "print"), ("std::io", "IO")],
        _ => &[],
    };
    let mut src = src.to_string();
    let mut count = 0usize;
    for (old, new) in rules {
        let (s, n) = word_subn(&src, old, new);
        src = s;
        count += n;
    }
    (src, count)
}

// ------------------------------------------------------------------ typescript

fn ts_ty(t: &str) -> String {
    let t = t.trim();
    if let Some(inner) = t.strip_suffix("[]") {
        return format!("[{}]", ts_ty(inner));
    }
    match t {
        "string" => "str".to_string(),
        "number" => "f64".to_string(),
        "boolean" => "bool".to_string(),
        "int" => "i64".to_string(),
        "void" => "void".to_string(),
        _ => "u64".to_string(),
    }
}

struct TsFn {
    start: usize,
    end: usize,
    name: String,
    params_raw: String,
    ret_raw: Option<String>,
    body_raw: String,
}

/// Manual equivalent of the regex
/// `function\s+(\w+)\s*\(([^)]*)\)\s*(?::\s*([\w\[\]|]+))?\s*\{([^}]*)\}` (re.S)
fn find_ts_fns(src: &str) -> Vec<TsFn> {
    let bytes = src.as_bytes();
    let mut fns = Vec::new();
    let mut i = 0usize;
    while i < src.len() {
        let rel = match src[i..].find("function") {
            Some(r) => r,
            None => break,
        };
        let start = i + rel;
        let mut p = start + "function".len();
        // \s+
        let ws_start = p;
        while p < src.len() && (bytes[p] as char).is_whitespace() {
            p += 1;
        }
        if p == ws_start {
            i = start + 1;
            continue;
        }
        // (\w+)
        let name_start = p;
        while p < src.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
            p += 1;
        }
        if p == name_start {
            i = start + 1;
            continue;
        }
        let name = src[name_start..p].to_string();
        while p < src.len() && (bytes[p] as char).is_whitespace() {
            p += 1;
        }
        if p >= src.len() || bytes[p] != b'(' {
            i = start + 1;
            continue;
        }
        p += 1;
        let params_start = p;
        while p < src.len() && bytes[p] != b')' {
            p += 1;
        }
        if p >= src.len() {
            break;
        }
        let params_raw = src[params_start..p].to_string();
        p += 1;
        while p < src.len() && (bytes[p] as char).is_whitespace() {
            p += 1;
        }
        let mut ret_raw: Option<String> = None;
        if p < src.len() && bytes[p] == b':' {
            p += 1;
            while p < src.len() && (bytes[p] as char).is_whitespace() {
                p += 1;
            }
            let r_start = p;
            while p < src.len()
                && (bytes[p].is_ascii_alphanumeric()
                    || matches!(bytes[p], b'_' | b'[' | b']' | b'|'))
            {
                p += 1;
            }
            if p == r_start {
                i = start + 1;
                continue;
            }
            ret_raw = Some(src[r_start..p].to_string());
            while p < src.len() && (bytes[p] as char).is_whitespace() {
                p += 1;
            }
        }
        if p >= src.len() || bytes[p] != b'{' {
            i = start + 1;
            continue;
        }
        p += 1;
        let body_start = p;
        while p < src.len() && bytes[p] != b'}' {
            p += 1;
        }
        if p >= src.len() {
            break;
        }
        let body_raw = src[body_start..p].to_string();
        let end = p + 1;
        fns.push(TsFn {
            start,
            end,
            name,
            params_raw,
            ret_raw,
            body_raw,
        });
        i = end;
    }
    fns
}

pub fn import_ts(src: &str) -> String {
    let mut out: Vec<String> =
        vec!["// generated by `rift import-ts` (subset transpiler; see docs/spec.md)".to_string()];
    let fns = find_ts_fns(src);
    for m in &fns {
        let mut params: Vec<String> = Vec::new();
        for p in m.params_raw.split(',') {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            if let Some((pn, pt)) = p.split_once(':') {
                params.push(format!("{}: {}", pn.trim(), ts_ty(pt)));
            } else {
                params.push(format!("{}: u64", p));
            }
        }
        let ret = match &m.ret_raw {
            Some(r) if r != "void" => format!(" -> {}", ts_ty(r)),
            _ => String::new(),
        };
        let mut body_lines: Vec<String> = Vec::new();
        let uses_io = m.body_raw.contains("console.log");
        for ln in m.body_raw.split('\n') {
            let mut ln = ln.trim().trim_end_matches(';').to_string();
            if ln.is_empty() {
                continue;
            }
            ln = ln.replace("console.log(", "print(");
            for kw in ["const", "let"] {
                if let Some(rest) = ln.strip_prefix(kw) {
                    if rest.starts_with(|c: char| c.is_whitespace()) {
                        ln = format!("let {}", rest.trim_start());
                        break;
                    }
                }
            }
            if let Some(rest) = ln.strip_prefix("return ") {
                ln = format!("ret {}", rest);
            } else if ln == "return" {
                ln = "ret".to_string();
            }
            body_lines.push(format!("  {}", ln));
        }
        let eff = if uses_io { " !IO" } else { "" };
        out.push(format!("fn {}({}){}{}:", m.name, params.join(", "), ret, eff));
        out.extend(body_lines);
        out.push(String::new());
    }
    // rest = fn_pat.sub("", src)
    let mut rest = String::new();
    let mut last = 0usize;
    for m in &fns {
        rest.push_str(&src[last..m.start]);
        last = m.end;
    }
    rest.push_str(&src[last..]);
    for ln in rest.split('\n') {
        if ln.contains("=>") && has_word_assign(ln) {
            out.push(format!(
                "# TODO(rift-import): arrow function (manual): {}",
                ln.trim()
            ));
        }
    }
    out.join("\n").trim_end().to_string() + "\n"
}

fn has_word_assign(ln: &str) -> bool {
    // re.search(r"(const|let)\s+\w+\s*=", ln)
    let bytes = ln.as_bytes();
    for kw in ["const", "let"] {
        let mut i = 0usize;
        while i + kw.len() <= ln.len() {
            if &ln[i..i + kw.len()] == kw {
                let mut p = i + kw.len();
                let ws0 = p;
                while p < ln.len() && (bytes[p] as char).is_whitespace() {
                    p += 1;
                }
                if p > ws0 {
                    let n0 = p;
                    while p < ln.len()
                        && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_')
                    {
                        p += 1;
                    }
                    if p > n0 {
                        while p < ln.len() && (bytes[p] as char).is_whitespace() {
                            p += 1;
                        }
                        if p < ln.len() && bytes[p] == b'=' {
                            return true;
                        }
                    }
                }
            }
            i += 1;
        }
    }
    false
}

// ------------------------------------------------------------------ python
// A subset Python parser mirroring the `ast` shapes `import_py` in
// src/rift/migrate.py consumes. Constructs outside the subset become
// `# TODO(rift-import)` lines exactly where Python's transpiler
// would put them (unsupported statement vs unsupported expression).

#[derive(Clone, Debug)]
enum PyExpr {
    Str(String),
    Bytes(String), // Python repr text, e.g. b'...'
    Complex(String), // preformatted Python repr, e.g. "3.5j"
    Bool(bool),
    NoneLit,
    Int(String), // normalized decimal
    Float(f64),
    Name(String),
    BinOp(Box<PyExpr>, String, Box<PyExpr>), // op tag; format checks support
    Unary(String, Box<PyExpr>),              // "USub" | "Not" | "UAdd" | "Invert"
    BoolOp(bool, Vec<PyExpr>),               // true=and
    Compare(Box<PyExpr>, Vec<(String, PyExpr)>),
    Call(Box<PyExpr>, Vec<PyExpr>),
    Attribute(Box<PyExpr>, String),
    Subscript(Box<PyExpr>, Box<PyExpr>),
    ListLit(Vec<PyExpr>),
    IfExp(Box<PyExpr>, Box<PyExpr>), // test, body (orelse dropped, like Python)
    Unsupported(&'static str),       // node type name for the ValueError path
}

#[derive(Clone, Debug)]
enum PyStmt {
    Return(Option<PyExpr>),
    Assign(String, PyExpr),
    AugAssign(String, String, PyExpr), // name, op tag ("Add"|...)
    Expr(PyExpr),
    If(PyExpr, Vec<PyStmt>, Vec<PyStmt>),
    For(String, PyExpr, Vec<PyStmt>),
    While(PyExpr, Vec<PyStmt>),
    Assert(PyExpr),
    Pass,
    UnsupportedStmt(&'static str, usize), // type name, lineno
}

#[derive(Clone, Debug)]
enum PyTop {
    Function(PyFn),
    Class(String, Vec<PyFn>),
    Stmt(PyStmt),
}

#[derive(Clone, Debug)]
struct PyFn {
    name: String,
    params: Vec<(String, Option<Ann>)>,
    retty: Option<Ann>,
    body: Vec<PyStmt>,
}

#[derive(Clone, Debug)]
enum Ann {
    NoneLit,
    Name(String),
    List(Box<Ann>),
    Other, // anything else -> _py_ty falls through to u64
}

fn py_ty(ann: &Option<Ann>) -> String {
    match ann {
        None => "u64".to_string(),
        Some(Ann::NoneLit) => "void".to_string(),
        Some(Ann::Name(n)) => match n.as_str() {
            "int" => "i64",
            "str" => "str",
            "float" => "f64",
            "bool" => "bool",
            "bytes" => "bytes",
            "list" => "[u64]",
            "dict" => "dict",
            _ => "u64",
        }
        .to_string(),
        Some(Ann::List(inner)) => format!("[{}]", py_ty(&Some((**inner).clone()))),
        Some(Ann::Other) => "u64".to_string(),
    }
}

struct LogicalLine {
    indent: usize,
    text: String,
    lineno: usize,
}

fn expand_tabs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut col = 0usize;
    for ch in s.chars() {
        match ch {
            '\t' => {
                let n = 8 - (col % 8);
                out.push_str(&" ".repeat(n));
                col += n;
            }
            '\n' => {
                out.push(ch);
                col = 0;
            }
            _ => {
                out.push(ch);
                col += 1;
            }
        }
    }
    out
}

/// Join continuation lines (unbalanced brackets / trailing backslash)
/// and drop blank + comment-only lines, like the tokenizer would.
fn logical_lines(src: &str) -> Vec<LogicalLine> {
    let src = expand_tabs(src);
    let mut lines: Vec<LogicalLine> = Vec::new();
    let mut cur: Option<(usize, String, usize)> = None;
    for (idx, raw) in src.split('\n').enumerate() {
        let lineno = idx + 1;
        let indent = raw.len() - raw.trim_start().len();
        let content = raw.trim_start().to_string();
        match &mut cur {
            None => {
                if content.is_empty() || content.starts_with('#') {
                    continue;
                }
                cur = Some((indent, content, lineno));
            }
            Some((_, text, _)) => {
                // explicit joining: the tokenizer removes a trailing
                // backslash (and the newline joining is whitespace)
                let tl = text.trim_end().len();
                text.truncate(tl);
                if text.ends_with('\\') && !text.ends_with("\\\\") {
                    text.pop();
                }
                text.push('\n');
                text.push_str(&content);
            }
        }
        let done = {
            let (_, text, _) = cur.as_ref().unwrap();
            bracket_balance(text) <= 0 && !ends_with_backslash(text)
        };
        if done {
            let (indent, text, ln) = cur.take().unwrap();
            lines.push(LogicalLine {
                indent,
                text,
                lineno: ln,
            });
        }
    }
    if let Some((indent, text, ln)) = cur.take() {
        lines.push(LogicalLine {
            indent,
            text,
            lineno: ln,
        });
    }
    lines
}

fn ends_with_backslash(text: &str) -> bool {
    // outside strings: cheap scan ignoring string contents
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match in_str {
            Some(q) => {
                if c == '\\' && prev != '\\' {
                    // skip escaped char
                    i += 1;
                } else if c == q {
                    in_str = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    in_str = Some(c);
                }
            }
        }
        prev = c;
        i += 1;
    }
    in_str.is_none() && text.trim_end().ends_with('\\')
}

fn bracket_balance(text: &str) -> i64 {
    let mut depth = 0i64;
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    for c in text.chars() {
        match in_str {
            Some(q) => {
                if c == q && prev != '\\' {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => in_str = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            },
        }
        prev = c;
    }
    depth
}

fn strip_comment(text: &str) -> String {
    // remove a trailing # comment (outside strings)
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    for (i, c) in text.char_indices() {
        match in_str {
            Some(q) => {
                if c == q && prev != '\\' {
                    in_str = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    in_str = Some(c);
                } else if c == '#' {
                    return text[..i].to_string();
                }
            }
        }
        prev = c;
    }
    text.to_string()
}

fn split_semicolons(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i64;
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    let mut cur = String::new();
    for c in text.chars() {
        match in_str {
            Some(q) => {
                cur.push(c);
                if c == q && prev != '\\' {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    in_str = Some(c);
                    cur.push(c);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ';' if depth == 0 => {
                    parts.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            },
        }
        prev = c;
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

/// Split a compound header line at its first top-level ':' ->
/// (header, inline suite). Suite is "" for the block form.
fn split_header_suite(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut depth = 0i64;
    let mut in_str: Option<u8> = None;
    let mut prev = 0u8;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        match in_str {
            Some(q) => {
                if c == q && prev != b'\\' {
                    in_str = None;
                }
            }
            None => match c {
                b'"' | b'\'' => in_str = Some(c),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b':' if depth == 0 => {
                    if bytes.get(i + 1).copied() != Some(b'=') {
                        return (&text[..i], &text[i + 1..]);
                    }
                }
                _ => {}
            },
        }
        prev = c;
        i += 1;
    }
    (text, "")
}

struct LineParser<'a> {
    lines: &'a [LogicalLine],
    pos: usize,
}

type Parse<T> = Result<T, String>;

impl<'a> LineParser<'a> {
    fn peek(&self) -> Option<&'a LogicalLine> {
        self.lines.get(self.pos)
    }

    /// Parse statements at exactly `indent` (block lines deeper).
    fn parse_block(&mut self, indent: usize) -> Vec<PyStmt> {
        let mut out = Vec::new();
        while let Some(l) = self.peek() {
            if l.indent < indent {
                break;
            }
            if l.indent > indent {
                // stray deeper line (should have been consumed by a
                // compound header); skip it defensively
                self.pos += 1;
                continue;
            }
            out.extend(self.parse_stmt());
        }
        out
    }

    /// Consume the indented block following a header line.
    fn child_block(&mut self) -> Vec<PyStmt> {
        match self.peek() {
            Some(l) => {
                let ind = l.indent;
                self.parse_block(ind)
            }
            _ => Vec::new(),
        }
    }

    fn parse_stmt(&mut self) -> Vec<PyStmt> {
        let l = self.peek().unwrap().clone_line();
        self.pos += 1;
        let text = strip_comment(&l.text).trim_end().to_string();
        let text = text.trim().to_string();
        // split simple statements on ';'
        let parts = split_semicolons(&text);
        if parts.len() > 1 {
            let mut out = Vec::new();
            for part in parts {
                out.extend(self.parse_simple(part.trim(), l.lineno, l.indent, false));
            }
            return out;
        }
        self.parse_simple(&text, l.lineno, l.indent, false)
    }

    /// Parse an inline suite (`if x: stmt; stmt2`): simple statements
    /// only (compound headers here are a Python SyntaxError; we
    /// degrade to a TODO line instead of crashing).
    fn parse_inline_stmts(&mut self, suite: &str, lineno: usize, indent: usize) -> Vec<PyStmt> {
        let mut out = Vec::new();
        for part in split_semicolons(suite) {
            let part = part.trim().to_string();
            if part.is_empty() {
                continue;
            }
            out.extend(self.parse_simple(&part, lineno, indent, true));
        }
        out
    }

    /// Suite body: inline statements when `suite` is non-empty,
    /// otherwise the indented block from following lines.
    fn suite_body(&mut self, suite: &str, lineno: usize, indent: usize) -> Vec<PyStmt> {
        if suite.trim().is_empty() {
            self.child_block()
        } else {
            self.parse_inline_stmts(suite, lineno, indent)
        }
    }

    fn parse_simple(
        &mut self,
        text: &str,
        lineno: usize,
        indent: usize,
        inline: bool,
    ) -> Vec<PyStmt> {
        let text = text.trim();
        let first_word = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        match first_word {
            "if" | "elif" => {
                if inline {
                    // compound statement in an inline suite: Python
                    // rejects this (SyntaxError); degrade gracefully.
                    return vec![PyStmt::UnsupportedStmt("If", lineno)];
                }
                let kw = if first_word == "if" { 2 } else { 4 };
                let (header, suite) = split_header_suite(text);
                let cond_src = header[kw..].trim();
                let cond = parse_expr(cond_src).unwrap_or(PyExpr::Unsupported("BoolOp"));
                let body = self.suite_body(suite, lineno, indent);
                let mut orelse: Vec<PyStmt> = Vec::new();
                if let Some(nl) = self.peek() {
                    if nl.indent == indent {
                        let nt_full = nl.text.clone();
                        let nt = nt_full.trim();
                        if nt.starts_with("else") && word_at(nt, 4) {
                            self.pos += 1;
                            let (_, esuite) = split_header_suite(nt);
                            orelse = self.suite_body(esuite, nl.lineno, indent);
                        } else if nt.starts_with("elif") && word_at(&nt, 4) {
                            // Python: orelse = [If(...)] -- nested if.
                            self.pos += 1;
                            orelse = self.parse_simple(nt, nl.lineno, indent, false);
                        }
                    }
                }
                vec![PyStmt::If(cond, body, orelse)]
            }
            "else" => {
                // stray else (should be consumed by If); consume suite
                let (header, suite) = split_header_suite(text);
                let _ = header;
                if suite.trim().is_empty() {
                    let _ = self.child_block();
                }
                vec![PyStmt::UnsupportedStmt("If", lineno)]
            }
            "for" => {
                if inline {
                    return vec![PyStmt::UnsupportedStmt("For", lineno)];
                }
                // for NAME in EXPR:
                let (header, suite) = split_header_suite(text);
                let rest = header[3..].trim();
                match split_top_keyword(rest, "in") {
                    Some((target, iter_src)) if is_identifier(target.trim()) => {
                        let it = parse_expr(iter_src.trim())
                            .unwrap_or(PyExpr::Unsupported("BoolOp"));
                        let body = self.suite_body(suite, lineno, indent);
                        self.consume_else_clause(indent);
                        vec![PyStmt::For(target.trim().to_string(), it, body)]
                    }
                    _ => {
                        let _ = self.suite_body(suite, lineno, indent);
                        self.consume_else_clause(indent);
                        vec![PyStmt::UnsupportedStmt("For", lineno)]
                    }
                }
            }
            "while" => {
                if inline {
                    return vec![PyStmt::UnsupportedStmt("While", lineno)];
                }
                let (header, suite) = split_header_suite(text);
                let cond_src = header[5..].trim();
                let cond = parse_expr(cond_src).unwrap_or(PyExpr::Unsupported("BoolOp"));
                let body = self.suite_body(suite, lineno, indent);
                self.consume_else_clause(indent);
                vec![PyStmt::While(cond, body)]
            }
            "try" | "with" | "class" | "def" | "async" => {
                let tyname = match first_word {
                    "try" => "Try",
                    "with" => "With",
                    "class" => "ClassDef",
                    "def" => "FunctionDef",
                    _ => "AsyncFunctionDef",
                };
                if inline {
                    return vec![PyStmt::UnsupportedStmt(tyname, lineno)];
                }
                let (_, suite) = split_header_suite(text);
                if suite.trim().is_empty() {
                    let _ = self.child_block();
                }
                // swallow except/finally/else clauses at same indent
                loop {
                    match self.peek() {
                        Some(nl) if nl.indent == indent => {
                            let nt_owned = nl.text.clone();
                            let nt = nt_owned.trim();
                            if nt.starts_with("except")
                                || nt.starts_with("finally")
                                || (nt.starts_with("else") && word_at(nt, 4))
                            {
                                self.pos += 1;
                                let (_, csuite) = split_header_suite(nt);
                                if csuite.trim().is_empty() {
                                    let _ = self.child_block();
                                }
                                continue;
                            }
                        }
                        _ => {}
                    }
                    break;
                }
                vec![PyStmt::UnsupportedStmt(tyname, lineno)]
            }
            "return" => {
                let rest = text[6..].trim();
                if rest.is_empty() {
                    vec![PyStmt::Return(None)]
                } else {
                    match parse_expr(rest) {
                        Ok(e) => vec![PyStmt::Return(Some(e))],
                        Err(_) => vec![PyStmt::Return(Some(PyExpr::Unsupported("Tuple")))],
                    }
                }
            }
            "assert" => {
                let rest = text[6..].trim();
                let parts = split_top_commas_vec(rest);
                let test_src = parts.first().map(|x| x.as_str()).unwrap_or(rest);
                match parse_expr(test_src.trim()) {
                    Ok(e) => vec![PyStmt::Assert(e)],
                    Err(_) => vec![PyStmt::Assert(PyExpr::Unsupported("BoolOp"))],
                }
            }
            "pass" => vec![PyStmt::Pass],
            "import" => vec![PyStmt::UnsupportedStmt("Import", lineno)],
            "from" => vec![PyStmt::UnsupportedStmt("ImportFrom", lineno)],
            "raise" => vec![PyStmt::UnsupportedStmt("Raise", lineno)],
            "del" => vec![PyStmt::UnsupportedStmt("Delete", lineno)],
            "global" => vec![PyStmt::UnsupportedStmt("Global", lineno)],
            "nonlocal" => vec![PyStmt::UnsupportedStmt("Nonlocal", lineno)],
            _ => {
                // AugAssign: NAME op= EXPR
                if let Some((name, op, rhs)) = match_augassign(text) {
                    return match parse_expr(rhs) {
                        Ok(e) => vec![PyStmt::AugAssign(name, op, e)],
                        Err(_) => vec![PyStmt::AugAssign(name, op, PyExpr::Unsupported("Tuple"))],
                    };
                }
                // AnnAssign: NAME: ann [= ...]
                if is_annassign_start(text) {
                    return vec![PyStmt::UnsupportedStmt("AnnAssign", lineno)];
                }
                // Assign: top-level '=' present (not ==/<=/>=/!=)
                if let Some(eq) = find_assign_eq(text) {
                    let lhs = text[..eq].trim();
                    let rhs = &text[eq + 1..];
                    if is_identifier(lhs) && find_assign_eq(rhs).is_none() {
                        return match parse_expr(rhs.trim()) {
                            Ok(e) => vec![PyStmt::Assign(lhs.to_string(), e)],
                            Err(_) => {
                                vec![PyStmt::Assign(lhs.to_string(), PyExpr::Unsupported("Tuple"))]
                            }
                        };
                    }
                    return vec![PyStmt::UnsupportedStmt("Assign", lineno)];
                }
                // expression statement
                match parse_expr(text) {
                    Ok(e) => vec![PyStmt::Expr(e)],
                    Err(_) => vec![PyStmt::Expr(PyExpr::Unsupported("Call"))],
                }
            }
        }
    }

    fn consume_else_clause(&mut self, indent: usize) {
        if let Some(nl) = self.peek() {
            if nl.indent == indent {
                let nt = nl.text.trim();
                if nt.starts_with("else") && word_at(nt, 4) {
                    self.pos += 1;
                    let (_, suite) = split_header_suite(nt);
                    if suite.trim().is_empty() {
                        let _ = self.child_block();
                    }
                }
            }
        }
    }
}

impl LogicalLine {
    fn clone_line(&self) -> LogicalLine {
        LogicalLine {
            indent: self.indent,
            text: self.text.clone(),
            lineno: self.lineno,
        }
    }
}

fn word_at(s: &str, n: usize) -> bool {
    // char at n is not a word char (or end)
    match s.as_bytes().get(n) {
        None => true,
        Some(&b) => !(b.is_ascii_alphanumeric() || b == b'_'),
    }
}

fn is_identifier(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    s.chars().all(|c| c.is_alphanumeric() || c == '_') && !s.is_empty()
}

/// Split `for` header on the top-level ` in ` keyword.
fn split_top_keyword<'a>(s: &'a str, kw: &'a str) -> Option<(&'a str, &'a str)> {
    let mut depth = 0i64;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + kw.len() <= s.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0
            && &s[i..i + kw.len()] == kw
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            && (i + kw.len() >= s.len()
                || !(bytes[i + kw.len()].is_ascii_alphanumeric()
                    || bytes[i + kw.len()] == b'_'))
        {
            return Some((&s[..i], &s[i + kw.len()..]));
        }
        i += 1;
    }
    None
}

fn split_top_commas_vec(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i64;
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    let mut cur = String::new();
    for c in s.chars() {
        match in_str {
            Some(q) => {
                cur.push(c);
                if c == q && prev != '\\' {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    in_str = Some(c);
                    cur.push(c);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => parts.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            },
        }
        prev = c;
    }
    parts.push(cur);
    parts
}

fn match_augassign(text: &str) -> Option<(String, String, &str)> {
    // NAME (+=|-=|*=|/=|//=|%=|**=|<<=|>>=|&=|\|=|^=) EXPR
    let t = text.trim_start();
    let mut end = 0usize;
    for (i, c) in t.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 || !is_identifier(&t[..end]) {
        return None;
    }
    let rest = t[end..].trim_start();
    for (op, tag) in [
        ("//=", "FloorDiv"),
        ("**=", "Pow"),
        ("+=", "Add"),
        ("-=", "Sub"),
        ("*=", "Mult"),
        ("/=", "Div"),
        ("%=", "Mod"),
        ("<<=", "LShift"),
        (">>=", "RShift"),
        ("&=", "BitAnd"),
        ("|=", "BitOr"),
        ("^=", "BitXor"),
    ] {
        if let Some(rhs) = rest.strip_prefix(op) {
            return Some((t[..end].to_string(), tag.to_string(), rhs.trim()));
        }
    }
    None
}

fn is_annassign_start(text: &str) -> bool {
    // NAME ':' at statement start (AnnAssign); excludes slices etc.
    // because those start with a non-identifier atom or contain
    // operators before the colon.
    let t = text.trim_start();
    let mut end = 0usize;
    for (i, c) in t.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 || !is_identifier(&t[..end]) {
        return false;
    }
    t[end..].trim_start().starts_with(':')
}

/// Index of a top-level assignment '=' (not ==, <=, >=, !=, :=).
fn find_assign_eq(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i64;
    let mut in_str: Option<u8> = None;
    let mut prev = 0u8;
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        match in_str {
            Some(q) => {
                if c == q && prev != b'\\' {
                    in_str = None;
                }
            }
            None => match c {
                b'"' | b'\'' => in_str = Some(c),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'=' if depth == 0 => {
                    let next = bytes.get(i + 1).copied();
                    let prevc = if i > 0 { bytes[i - 1] } else { 0 };
                    if next != Some(b'=')
                        && !matches!(prevc, b'=' | b'<' | b'>' | b'!' | b':')
                    {
                        return Some(i);
                    }
                }
                _ => {}
            },
        }
        prev = c;
        i += 1;
    }
    None
}

// ------------------------------------------------------------ expressions

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(String),     // raw literal text
    Str(String),     // decoded value
    Bytes(String),   // decoded bytes as latin1 string
    RawStr(String),  // raw string decoded content (no escapes)
    BadStr,          // f-string literal (JoinedStr node)
    Name(String),
    Op(String),
    Eof,
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
}

impl Lexer {
    fn new(s: &str) -> Lexer {
        Lexer {
            chars: s.chars().collect(),
            pos: 0,
        }
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn peek2(&self) -> Option<char> {
        self.chars.get(self.pos + 1).copied()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }
}

fn lex_all(s: &str) -> Result<Vec<Tok>, String> {
    let mut lx = Lexer::new(s);
    let mut toks = Vec::new();
    loop {
        lx.skip_ws();
        let c = match lx.peek() {
            Some(c) => c,
            None => break,
        };
        // string prefixes
        if c.is_alphabetic() || c == '_' {
            // possibly a string prefix: [rRbBfFuU]{1,2} followed by quote
            let save = lx.pos;
            let mut prefix = String::new();
            let mut j = lx.pos;
            while j < lx.chars.len()
                && lx.chars[j].is_ascii_alphabetic()
                && lx.chars[j].len_utf8() == 1
                && prefix.len() < 2
            {
                prefix.push(lx.chars[j]);
                j += 1;
            }
            let pfx_ok = !prefix.is_empty()
                && prefix
                    .chars()
                    .all(|c| matches!(c, 'r' | 'R' | 'b' | 'B' | 'f' | 'F' | 'u' | 'U'));
            if pfx_ok && matches!(lx.chars.get(j), Some('"') | Some('\'')) {
                lx.pos = j;
                match lex_string(&mut lx, &prefix) {
                    Ok((val, is_bytes)) => {
                        toks.push(if is_bytes { Tok::Bytes(val) } else { Tok::Str(val) })
                    }
                    Err(e) if e == "JoinedStr" => toks.push(Tok::BadStr),
                    Err(e) => return Err(e),
                }
                continue;
            }
            lx.pos = save;
            // name
            let start = lx.pos;
            while matches!(lx.peek(), Some(c) if c.is_alphanumeric() || c == '_') {
                lx.pos += 1;
            }
            toks.push(Tok::Name(lx.chars[start..lx.pos].iter().collect()));
            continue;
        }
        match c {
            '"' | '\'' => {
                match lex_string(&mut lx, "") {
                    Ok((val, is_bytes)) => {
                        toks.push(if is_bytes { Tok::Bytes(val) } else { Tok::Str(val) })
                    }
                    Err(e) if e == "JoinedStr" => toks.push(Tok::BadStr),
                    Err(e) => return Err(e),
                }
            }
            '0'..='9' | '.' if c.is_ascii_digit() || lx.peek2().map_or(false, |d| d.is_ascii_digit()) => {
                toks.push(Tok::Num(lex_number(&mut lx)?));
            }
            _ => {
                // operators / punctuation (longest match)
                let ops = [
                    "**=", "//=", "<<=", ">>=", "==", "!=", "<=", ">=", "**", "//",
                    "<<", ">>", ":=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
                    "+", "-", "*", "/", "%", "<", ">", "=", "(", ")", "[", "]", ",",
                    ":", ".", "&", "|", "^", "~", ";", "{", "}",
                ];
                let rest: String = lx.chars[lx.pos..].iter().collect();
                let mut hit: Option<&str> = None;
                for op in ops {
                    if rest.starts_with(op) {
                        hit = Some(op);
                        break;
                    }
                }
                match hit {
                    Some(op) => {
                        lx.pos += op.len();
                        toks.push(Tok::Op(op.to_string()));
                    }
                    None => {
                        lx.pos += 1;
                        toks.push(Tok::Op(c.to_string()));
                    }
                }
            }
        }
    }
    toks.push(Tok::Eof);
    Ok(toks)
}

fn lex_string(lx: &mut Lexer, prefix: &str) -> Result<(String, bool), String> {
    let pfx = prefix.to_ascii_lowercase();
    let is_bytes = pfx.contains('b');
    let is_raw = pfx.contains('r');
    let is_fstr = pfx.contains('f');
    if is_fstr {
        // consume the literal raw, then report the JoinedStr node
        let q = lx.bump().unwrap();
        let triple = lx.peek() == Some(q) && lx.peek2() == Some(q);
        if triple {
            lx.pos += 2;
        }
        let mut prev = '\0';
        loop {
            let c = match lx.bump() {
                Some(c) => c,
                None => break,
            };
            if c == q && prev != '\\' {
                if triple {
                    if lx.peek() == Some(q) && lx.peek2() == Some(q) {
                        lx.pos += 2;
                        break;
                    }
                } else {
                    break;
                }
            }
            prev = c;
        }
        return Err("JoinedStr".to_string());
    }
    let q = lx.bump().unwrap();
    let triple = lx.peek() == Some(q) && lx.peek2() == Some(q);
    if triple {
        lx.pos += 2;
    }
    let mut out = String::new();
    loop {
        let c = match lx.bump() {
            Some(c) => c,
            None => return Err("SyntaxError".to_string()),
        };
        if c == q {
            if triple {
                if lx.peek() == Some(q) && lx.peek2() == Some(q) {
                    lx.pos += 2;
                    break;
                }
            } else {
                break;
            }
            out.push(c);
            continue;
        }
        if c == '\\' && !is_raw {
            match lx.bump() {
                Some(e) => {
                    out.push_str(&decode_escape(e, lx)?);
                }
                None => return Err("SyntaxError".to_string()),
            }
            continue;
        }
        out.push(c);
    }
    Ok((out, is_bytes))
}

fn decode_escape(e: char, lx: &mut Lexer) -> Result<String, String> {
    Ok(match e {
        'n' => "\n".to_string(),
        't' => "\t".to_string(),
        'r' => "\r".to_string(),
        '0'..='7' => {
            let mut v = e.to_digit(8).unwrap();
            for _ in 0..2 {
                match lx.peek() {
                    Some(d) if ('0'..='7').contains(&d) => {
                        lx.pos += 1;
                        v = v * 8 + d.to_digit(8).unwrap();
                    }
                    _ => break,
                }
            }
            char::from_u32(v).unwrap_or('\0').to_string()
        }
        'x' => {
            let mut v = 0u32;
            for _ in 0..2 {
                match lx.bump() {
                    Some(d) if d.is_ascii_hexdigit() => {
                        v = v * 16 + d.to_digit(16).unwrap();
                    }
                    _ => return Err("SyntaxError".to_string()),
                }
            }
            char::from_u32(v).unwrap_or('\0').to_string()
        }
        'u' => {
            let mut v = 0u32;
            for _ in 0..4 {
                match lx.bump() {
                    Some(d) if d.is_ascii_hexdigit() => {
                        v = v * 16 + d.to_digit(16).unwrap();
                    }
                    _ => return Err("SyntaxError".to_string()),
                }
            }
            char::from_u32(v).unwrap_or('\0').to_string()
        }
        'U' => {
            let mut v = 0u32;
            for _ in 0..8 {
                match lx.bump() {
                    Some(d) if d.is_ascii_hexdigit() => {
                        v = v * 16 + d.to_digit(16).unwrap();
                    }
                    _ => return Err("SyntaxError".to_string()),
                }
            }
            char::from_u32(v).unwrap_or('\0').to_string()
        }
        other => other.to_string(),
    })
}

fn lex_number(lx: &mut Lexer) -> Result<String, String> {
    let start = lx.pos;
    // hex/oct/bin
    if lx.peek() == Some('0')
        && matches!(lx.peek2(), Some('x') | Some('X') | Some('o') | Some('O') | Some('b') | Some('B'))
    {
        lx.pos += 2;
        while matches!(lx.peek(), Some(c) if c.is_ascii_alphanumeric() || c=='_') {
            lx.pos += 1;
        }
        return Ok(lx.chars[start..lx.pos].iter().collect());
    }
    let mut seen_dot = false;
    let mut seen_exp = false;
    while let Some(c) = lx.peek() {
        match c {
            '0'..='9' | '_' => lx.pos += 1,
            '.' if !seen_dot && !seen_exp => {
                // '.' could start attribute; number only when digit follows handled by caller entry
                seen_dot = true;
                lx.pos += 1;
            }
            'e' | 'E' if !seen_exp => {
                seen_exp = true;
                lx.pos += 1;
                if matches!(lx.peek(), Some('+') | Some('-')) {
                    lx.pos += 1;
                }
            }
            _ => break,
        }
    }
    if matches!(lx.peek(), Some('j') | Some('J')) {
        lx.pos += 1; // complex literal -> parses as Constant(complex); formatter reprs it
    }
    Ok(lx.chars[start..lx.pos].iter().collect())
}

fn format_complex(raw: &str) -> String {
    // Python repr of a pure-imaginary literal: 1j -> "1j",
    // 1000.0j -> "1000j", 1e16j -> "1e+16j", 0.5j -> "0.5j".
    let t: String = raw.chars().filter(|&c| c != '_').collect();
    let body = &t[..t.len() - 1];
    match body.parse::<f64>() {
        Ok(v) => {
            let mut s = rift_core::json::py_float_repr(v);
            if let Some(stripped) = s.strip_suffix(".0") {
                s = stripped.to_string();
            }
            format!("{}j", s)
        }
        Err(_) => "0j".to_string(),
    }
}

fn normalize_int(raw: &str) -> String {
    let t: String = raw.chars().filter(|&c| c != '_').collect();
    let lower = t.to_ascii_lowercase();
    let parsed: Option<i128> = if let Some(hex) = lower.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).ok()
    } else if let Some(oct) = lower.strip_prefix("0o") {
        i128::from_str_radix(oct, 8).ok()
    } else if let Some(bin) = lower.strip_prefix("0b") {
        i128::from_str_radix(bin, 2).ok()
    } else {
        t.parse::<i128>().ok()
    };
    match parsed {
        Some(v) => v.to_string(),
        None => {
            // huge/bignum: best-effort decimal (strip underscores;
            // hex handled by manual conversion for short strings)
            if let Some(hex) = lower.strip_prefix("0x") {
                let mut v = String::from("0");
                let _ = &mut v;
                // manual big-hex to decimal
                let mut digits: Vec<u8> = vec![0];
                for ch in hex.bytes() {
                    let d = (ch as char).to_digit(16).unwrap_or(0) as u32;
                    let mut carry = d;
                    for dig in digits.iter_mut() {
                        let cur = (*dig as u32) * 16 + carry;
                        *dig = (cur % 10) as u8;
                        carry = cur / 10;
                    }
                    while carry > 0 {
                        digits.push((carry % 10) as u8);
                        carry /= 10;
                    }
                }
                digits.iter().rev().map(|d| (b'0' + d) as char).collect()
            } else {
                t.trim_start_matches('0').to_string()
            }
        }
    }
}

fn normalize_float(raw: &str) -> PyExpr {
    let t: String = raw.chars().filter(|&c| c != '_').collect();
    match t.parse::<f64>() {
        Ok(v) => PyExpr::Float(v),
        Err(_) => PyExpr::Unsupported("Constant"),
    }
}

struct ExprParser {
    toks: Vec<Tok>,
    pos: usize,
}

impl ExprParser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos.min(self.toks.len() - 1)]
    }
    fn bump(&mut self) -> Tok {
        let t = self.toks[self.pos.min(self.toks.len() - 1)].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)]
    }
    fn at_op(&self, op: &str) -> bool {
        matches!(self.peek(), Tok::Op(o) if o == op)
    }
    fn at_name(&self, n: &str) -> bool {
        matches!(self.peek(), Tok::Name(s) if s == n)
    }
    fn eat_op(&mut self, op: &str) -> bool {
        if self.at_op(op) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn parse_conditional(&mut self) -> Parse<PyExpr> {
        let first = self.parse_or()?;
        if self.at_name("if") {
            self.bump();
            let test = self.parse_or()?;
            if !self.at_name("else") {
                return Err("SyntaxError".to_string());
            }
            self.bump();
            let _orelse = self.parse_conditional()?;
            return Ok(PyExpr::IfExp(Box::new(test), Box::new(first)));
        }
        Ok(first)
    }

    fn parse_or(&mut self) -> Parse<PyExpr> {
        let mut vals = vec![self.parse_and()?];
        while self.at_name("or") {
            self.bump();
            vals.push(self.parse_and()?);
        }
        if vals.len() == 1 {
            Ok(vals.pop().unwrap())
        } else {
            Ok(PyExpr::BoolOp(false, vals))
        }
    }

    fn parse_and(&mut self) -> Parse<PyExpr> {
        let mut vals = vec![self.parse_not()?];
        while self.at_name("and") {
            self.bump();
            vals.push(self.parse_not()?);
        }
        if vals.len() == 1 {
            Ok(vals.pop().unwrap())
        } else {
            Ok(PyExpr::BoolOp(true, vals))
        }
    }

    fn parse_not(&mut self) -> Parse<PyExpr> {
        if self.at_name("not") {
            self.bump();
            let operand = self.parse_not()?;
            return Ok(PyExpr::Unary("Not".to_string(), Box::new(operand)));
        }
        self.parse_compare()
    }

    fn parse_compare(&mut self) -> Parse<PyExpr> {
        let left = self.parse_bitor()?;
        let mut ops: Vec<(String, PyExpr)> = Vec::new();
        loop {
            let mut pre_consumed = false;
            let op = match self.peek() {
                Tok::Op(o) if ["==", "!=", "<", "<=", ">", ">="].contains(&o.as_str()) => {
                    o.clone()
                }
                Tok::Name(n) if n == "in" => "in".to_string(),
                Tok::Name(n) if n == "is" => {
                    self.bump();
                    pre_consumed = true;
                    if self.at_name("not") {
                        self.bump();
                        "is not".to_string()
                    } else {
                        "is".to_string()
                    }
                }
                Tok::Name(n) if n == "not" => {
                    // only "not in" continues a compare
                    let save = self.pos;
                    self.bump();
                    if self.at_name("in") {
                        "not in".to_string()
                    } else {
                        self.pos = save;
                        break;
                    }
                }
                _ => break,
            };
            if !pre_consumed {
                self.bump();
            }
            let rhs = self.parse_bitor()?;
            ops.push((op, rhs));
        }
        if ops.is_empty() {
            Ok(left)
        } else {
            Ok(PyExpr::Compare(Box::new(left), ops))
        }
    }

    fn parse_bitor(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["|"], ExprParser::parse_bitxor)
    }
    fn parse_bitxor(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["^"], ExprParser::parse_bitand)
    }
    fn parse_bitand(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["&"], ExprParser::parse_shift)
    }
    fn parse_shift(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["<<", ">>"], ExprParser::parse_arith)
    }
    fn parse_arith(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["+", "-"], ExprParser::parse_term)
    }
    fn parse_term(&mut self) -> Parse<PyExpr> {
        self.parse_binlevel(&["*", "/", "%", "//"], ExprParser::parse_unary)
    }

    fn parse_binlevel(
        &mut self,
        ops: &[&str],
        sub: fn(&mut ExprParser) -> Parse<PyExpr>,
    ) -> Parse<PyExpr> {
        let mut left = sub(self)?;
        loop {
            let op = match self.peek() {
                Tok::Op(o) if ops.contains(&o.as_str()) => o.clone(),
                _ => break,
            };
            self.bump();
            let right = sub(self)?;
            left = PyExpr::BinOp(Box::new(left), op, Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Parse<PyExpr> {
        match self.peek() {
            Tok::Op(o) if o == "-" => {
                self.bump();
                Ok(PyExpr::Unary("USub".to_string(), Box::new(self.parse_unary()?)))
            }
            Tok::Op(o) if o == "+" => {
                self.bump();
                Ok(PyExpr::Unary("UAdd".to_string(), Box::new(self.parse_unary()?)))
            }
            Tok::Op(o) if o == "~" => {
                self.bump();
                Ok(PyExpr::Unary("Invert".to_string(), Box::new(self.parse_unary()?)))
            }
            _ => self.parse_pow(),
        }
    }

    fn parse_pow(&mut self) -> Parse<PyExpr> {
        let left = self.parse_postfix()?;
        if self.at_op("**") {
            self.bump();
            let right = self.parse_unary()?;
            return Ok(PyExpr::BinOp(Box::new(left), "**".to_string(), Box::new(right)));
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> Parse<PyExpr> {
        let mut e = self.parse_atom()?;
        loop {
            if self.at_op("(") {
                self.bump();
                let mut args = Vec::new();
                let mut unsupported: Option<&'static str> = None;
                if !self.at_op(")") {
                    loop {
                        if self.at_op("**") {
                            // **kwargs lands in node.keywords: dropped
                            self.bump();
                            let _ = self.parse_conditional();
                        } else if self.at_op("*") {
                            self.bump();
                            let _ = self.parse_conditional();
                            unsupported = Some("Starred");
                        } else if matches!(self.peek(), Tok::Name(_))
                            && matches!(self.peek_at(1), Tok::Op(o) if o == "=")
                        {
                            // keyword argument: Python ignores
                            // node.keywords, so swallow and drop it
                            self.bump();
                            self.bump();
                            let _ = self.parse_conditional();
                        } else {
                            match self.parse_conditional() {
                                Ok(a) => args.push(a),
                                Err(x) => return Err(x),
                            }
                        }
                        if !self.eat_op(",") {
                            break;
                        }
                        if self.at_op(")") {
                            break;
                        }
                    }
                }
                if !self.eat_op(")") {
                    return Err("SyntaxError".to_string());
                }
                e = match unsupported {
                    Some(u) => PyExpr::Unsupported(u),
                    None => PyExpr::Call(Box::new(e), args),
                };
            } else if self.at_op(".") {
                self.bump();
                match self.bump() {
                    Tok::Name(n) => e = PyExpr::Attribute(Box::new(e), n),
                    _ => return Err("SyntaxError".to_string()),
                }
            } else if self.at_op("[") {
                self.bump();
                // node.slice kinds: plain expr -> Subscript; ':' ->
                // Slice; ',' at top level -> Tuple (a slice after a
                // comma, or a comma after a slice, is still Tuple).
                let mut bad: Option<&'static str> = None;
                let mut idx: Option<PyExpr> = None;
                if self.at_op(":") {
                    bad = Some("Slice");
                } else if self.at_op(",") {
                    bad = Some("Tuple");
                } else {
                    idx = Some(self.parse_conditional()?);
                    if self.at_op(":") {
                        bad = Some("Slice");
                    } else if self.at_op(",") {
                        bad = Some("Tuple");
                    }
                }
                match bad {
                    None => {
                        if !self.eat_op("]") {
                            return Err("SyntaxError".to_string());
                        }
                        e = PyExpr::Subscript(Box::new(e), Box::new(idx.unwrap()));
                    }
                    Some(kind) => {
                        let mut depth = 1i64;
                        let mut saw_comma = false;
                        while depth > 0 {
                            match self.bump() {
                                Tok::Op(o) if o == "[" || o == "(" || o == "{" => {
                                    depth += 1
                                }
                                Tok::Op(o) if o == "]" || o == ")" || o == "}" => {
                                    depth -= 1
                                }
                                Tok::Op(o) if o == "," && depth == 1 => saw_comma = true,
                                Tok::Eof => break,
                                _ => {}
                            }
                        }
                        e = PyExpr::Unsupported(if kind == "Slice" && saw_comma {
                            "Tuple"
                        } else {
                            kind
                        });
                    }
                }
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn parse_atom(&mut self) -> Parse<PyExpr> {
        match self.bump() {
            Tok::Str(mut s) => {
                // adjacent literal concatenation: "a" "b" -> "ab"
                while let Tok::Str(s2) = self.peek().clone() {
                    self.bump();
                    s.push_str(&s2);
                }
                Ok(PyExpr::Str(s))
            }
            Tok::Bytes(mut b) => {
                while let Tok::Bytes(b2) = self.peek().clone() {
                    self.bump();
                    b.push_str(&b2);
                }
                Ok(PyExpr::Bytes(b))
            }
            Tok::BadStr => Ok(PyExpr::Unsupported("JoinedStr")),
            Tok::RawStr(s) => Ok(PyExpr::Str(s)),
            Tok::Num(raw) => {
                if raw.ends_with('j') || raw.ends_with('J') {
                    Ok(PyExpr::Complex(format_complex(&raw)))
                } else if raw.contains('.') || raw.contains('e') || raw.contains('E') {
                    Ok(normalize_float(&raw))
                } else {
                    Ok(PyExpr::Int(normalize_int(&raw)))
                }
            }
            Tok::Name(n) => match n.as_str() {
                "True" => Ok(PyExpr::Bool(true)),
                "False" => Ok(PyExpr::Bool(false)),
                "None" => Ok(PyExpr::NoneLit),
                "await" => {
                    let _ = self.parse_postfix();
                    Ok(PyExpr::Unsupported("Await"))
                }
                "yield" => {
                    let is_from = self.at_name("from");
                    if is_from {
                        self.bump();
                    }
                    let follows = match self.peek() {
                        Tok::Eof => false,
                        Tok::Op(o) => {
                            !matches!(o.as_str(), "," | ")" | "]" | "}" | ":" | ";")
                        }
                        _ => true,
                    };
                    if follows {
                        let _ = self.parse_conditional();
                    }
                    Ok(PyExpr::Unsupported(if is_from {
                        "YieldFrom"
                    } else {
                        "Yield"
                    }))
                }
                "lambda" => {
                    // consume params up to ':' at depth 0, then the
                    // body expression (both discarded)
                    let mut depth = 0i64;
                    loop {
                        match self.peek().clone() {
                            Tok::Eof => break,
                            Tok::Op(o) if o == "(" || o == "[" || o == "{" => {
                                depth += 1;
                                self.bump();
                            }
                            Tok::Op(o) if o == ")" || o == "]" || o == "}" => {
                                if depth == 0 {
                                    break;
                                }
                                depth -= 1;
                                self.bump();
                            }
                            Tok::Op(o) if o == ":" && depth == 0 => {
                                self.bump();
                                break;
                            }
                            Tok::Op(o) if o == "," && depth == 0 => break,
                            _ => {
                                self.bump();
                            }
                        }
                    }
                    let _ = self.parse_conditional();
                    Ok(PyExpr::Unsupported("Lambda"))
                }
                _ => Ok(PyExpr::Name(n)),
            },
            Tok::Op(o) if o == "(" => {
                if self.at_op(")") {
                    self.bump();
                    return Ok(PyExpr::Unsupported("Tuple"));
                }
                let first = self.parse_conditional()?;
                if self.at_op(",") {
                    // tuple literal -> unsupported Tuple node; swallow rest
                    let mut depth = 1i64;
                    while depth > 0 {
                        match self.bump() {
                            Tok::Op(x) if x == "(" || x == "[" || x == "{" => depth += 1,
                            Tok::Op(x) if x == ")" || x == "]" || x == "}" => depth -= 1,
                            Tok::Eof => break,
                            _ => {}
                        }
                    }
                    return Ok(PyExpr::Unsupported("Tuple"));
                }
                if !self.eat_op(")") {
                    return Err("SyntaxError".to_string());
                }
                Ok(first)
            }
            Tok::Op(o) if o == "[" => {
                let mut elts = Vec::new();
                if !self.at_op("]") {
                    if self.at_op("*") {
                        return Err("Starred".to_string());
                    }
                    elts.push(self.parse_conditional()?);
                    if self.at_name("for") {
                        // list comprehension: swallow to ']'
                        let mut depth = 1i64;
                        while depth > 0 {
                            match self.bump() {
                                Tok::Op(x) if x == "[" || x == "(" || x == "{" => {
                                    depth += 1
                                }
                                Tok::Op(x) if x == "]" || x == ")" || x == "}" => {
                                    depth -= 1
                                }
                                Tok::Eof => break,
                                _ => {}
                            }
                        }
                        return Ok(PyExpr::Unsupported("ListComp"));
                    }
                    while self.eat_op(",") {
                        if self.at_op("]") {
                            break;
                        }
                        if self.at_op("*") {
                            return Err("Starred".to_string());
                        }
                        elts.push(self.parse_conditional()?);
                    }
                }
                if !self.eat_op("]") {
                    return Err("SyntaxError".to_string());
                }
                Ok(PyExpr::ListLit(elts))
            }
            Tok::Op(o) if o == "{" => {
                // dict/set literal (or comprehension): unsupported
                let mut depth = 1i64;
                let mut is_dict = false;
                let mut saw_for = false;
                while depth > 0 {
                    match self.bump() {
                        Tok::Op(x) if x == "{" || x == "[" || x == "(" => depth += 1,
                        Tok::Op(x) if x == "}" || x == "]" || x == ")" => depth -= 1,
                        Tok::Op(x) if x == ":" && depth == 1 => is_dict = true,
                        Tok::Name(x) if x == "for" && depth == 1 => saw_for = true,
                        Tok::Eof => break,
                        _ => {}
                    }
                }
                Ok(PyExpr::Unsupported(if saw_for {
                    if is_dict { "DictComp" } else { "SetComp" }
                } else if is_dict {
                    "Dict"
                } else {
                    "Set"
                }))
            }
            _ => Err("SyntaxError".to_string()),
        }
    }
}

fn parse_expr(src: &str) -> Parse<PyExpr> {
    let toks = lex_all(src)?;
    let mut p = ExprParser { toks, pos: 0 };
    let e = p.parse_conditional()?;
    if !matches!(p.peek(), Tok::Eof) {
        // trailing tokens (e.g. tuple-forming comma): Python would
        // have built a Tuple node; format step then rejects it.
        return Ok(PyExpr::Unsupported("Tuple"));
    }
    Ok(e)
}

// ------------------------------------------------------------ formatting
// Mirrors _py_expr: Err(type_name) == ValueError("unsupported python
// expression: <type_name>").

fn py_expr(e: &PyExpr) -> Result<String, String> {
    match e {
        PyExpr::Str(s) => Ok(rift_core::json::py_str_repr(s).replace('\'', "\"")),
        PyExpr::Bytes(b) => Ok(py_bytes_repr(b)),
        PyExpr::Complex(s) => Ok(s.clone()),
        PyExpr::Bool(true) => Ok("true".to_string()),
        PyExpr::Bool(false) => Ok("false".to_string()),
        PyExpr::NoneLit => Ok("None".to_string()),
        PyExpr::Int(v) => Ok(v.clone()),
        PyExpr::Float(v) => Ok(rift_core::json::py_float_repr(*v)),
        PyExpr::Name(n) => Ok(n.clone()),
        PyExpr::BinOp(l, op, r) => {
            let mapped = match op.as_str() {
                "+" => "+",
                "-" => "-",
                "*" => "*",
                "/" => "/",
                "%" => "%",
                "//" => "/",
                _ => return Err("BinOp".to_string()),
            };
            Ok(format!("{} {} {}", py_expr(l)?, mapped, py_expr(r)?))
        }
        PyExpr::Unary(tag, x) => {
            if tag == "USub" {
                Ok(format!("-{}", py_expr(x)?))
            } else {
                Err("UnaryOp".to_string())
            }
        }
        PyExpr::BoolOp(is_and, vals) => {
            let op = if *is_and { " and " } else { " or " };
            let parts: Result<Vec<String>, String> =
                vals.iter().map(py_expr).collect();
            Ok(parts?.join(op))
        }
        PyExpr::Compare(l, ops) => {
            if ops.len() != 1 {
                return Err("Compare".to_string());
            }
            let (op, r) = &ops[0];
            let mapped = match op.as_str() {
                "==" => "==",
                "!=" => "!=",
                "<" => "<",
                "<=" => "<=",
                ">" => ">",
                ">=" => ">=",
                _ => return Err("Compare".to_string()),
            };
            Ok(format!("{} {} {}", py_expr(l)?, mapped, py_expr(r)?))
        }
        PyExpr::Call(func, args) => {
            let fname = match &**func {
                PyExpr::Name(n) => Some(n.clone()),
                _ => None,
            };
            let fname = match fname {
                Some(f) => f,
                None => return Err("Call".to_string()),
            };
            let arg_exprs: Result<Vec<String>, String> =
                args.iter().map(py_expr).collect();
            let arg_exprs = arg_exprs?;
            match fname.as_str() {
                "print" => Ok(format!("print({})", arg_exprs.join(", "))),
                "len" => {
                    let a = arg_exprs.first().cloned().unwrap_or_else(|| "0".to_string());
                    Ok(format!("len({})", a))
                }
                "str" | "int" | "float" => {
                    Ok(arg_exprs.into_iter().next().unwrap_or_else(|| "0".to_string()))
                }
                _ => Ok(format!("{}({})", fname, arg_exprs.join(", "))),
            }
        }
        PyExpr::Attribute(base, attr) => {
            let b = py_expr(base)?;
            if attr == "append" {
                Ok(format!("{}.push", b))
            } else {
                Ok(format!("{}.{}", b, attr))
            }
        }
        PyExpr::Subscript(v, s) => Ok(format!("{}[{}]", py_expr(v)?, py_expr(s)?)),
        PyExpr::ListLit(elts) => {
            let parts: Result<Vec<String>, String> = elts.iter().map(py_expr).collect();
            Ok(format!("[{}]", parts?.join(", ")))
        }
        PyExpr::IfExp(test, body) => {
            Ok(format!("(if {}: {})", py_expr(test)?, py_expr(body)?))
        }
        PyExpr::Unsupported(t) => Err(t.to_string()),
    }
}

fn py_bytes_repr(b: &str) -> String {
    // repr(bytes): b'...' with single quotes unless content has one
    let has_sq = b.contains('\'');
    let q = if has_sq && !b.contains('"') { '"' } else { '\'' };
    let mut out = String::from("b");
    out.push(q);
    for ch in b.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

// ------------------------------------------------------------ statements

struct TranspileState {
    mutable: HashSet<String>,
    bound: HashSet<String>,
}

fn py_stmts(stmts: &[PyStmt], ind: usize, out: &mut Vec<String>, st: &mut TranspileState) {
    let pad = " ".repeat(ind);
    for stmt in stmts {
        let r: Result<(), String> = (|| {
            match stmt {
                PyStmt::Return(None) => {
                    out.push(format!("{}ret", pad));
                }
                PyStmt::Return(Some(e)) => {
                    out.push(format!("{}ret {}", pad, py_expr(e)?));
                }
                PyStmt::Assign(name, e) => {
                    if st.bound.contains(name) {
                        out.push(format!("{}{} = {}", pad, name, py_expr(e)?));
                    } else {
                        st.bound.insert(name.clone());
                        let kw = if st.mutable.contains(name) { "mut" } else { "let" };
                        out.push(format!("{}{} {} = {}", pad, kw, name, py_expr(e)?));
                    }
                }
                PyStmt::AugAssign(name, op, e) => {
                    let mapped = match op.as_str() {
                        "Add" => "+",
                        "Sub" => "-",
                        "Mult" => "*",
                        _ => "+",
                    };
                    out.push(format!(
                        "{}{} = {} {} {}",
                        pad,
                        name,
                        name,
                        mapped,
                        py_expr(e)?
                    ));
                }
                PyStmt::Expr(e) => {
                    out.push(format!("{}{}", pad, py_expr(e)?));
                }
                PyStmt::If(test, body, orelse) => {
                    out.push(format!("{}if {}:", pad, py_expr(test)?));
                    py_stmts(body, ind + 2, out, st);
                    if !orelse.is_empty() {
                        out.push(format!("{}else:", pad));
                        py_stmts(orelse, ind + 2, out, st);
                    }
                }
                PyStmt::For(target, iter, body) => {
                    out.push(format!(
                        "{}for {} in {}:",
                        pad,
                        target,
                        py_expr(iter)?
                    ));
                    py_stmts(body, ind + 2, out, st);
                }
                PyStmt::While(test, body) => {
                    out.push(format!("{}while {}:", pad, py_expr(test)?));
                    py_stmts(body, ind + 2, out, st);
                }
                PyStmt::Assert(test) => {
                    out.push(format!("{}assert {}", pad, py_expr(test)?));
                }
                PyStmt::Pass => {
                    out.push(format!("{}let _unit: u64 = 0", pad));
                }
                PyStmt::UnsupportedStmt(ty, lineno) => {
                    out.push(format!(
                        "{}# TODO(rift-import): unsupported python {} (line {})",
                        pad, ty, lineno
                    ));
                }
            }
            Ok(())
        })();
        if let Err(msg) = r {
            out.push(format!(
                "{}# TODO(rift-import): unsupported python expression: {}",
                pad, msg
            ));
        }
    }
}

fn collect_mutable(stmts: &[PyStmt], mutable: &mut HashSet<String>, seen_assign: &mut HashSet<String>) {
    // pyast.walk order is BFS; the resulting SETS are order-independent
    // (duplicate-detection for Assign targets only cares about counts).
    fn walk(
        stmts: &[PyStmt],
        mutable: &mut HashSet<String>,
        seen_assign: &mut HashSet<String>,
    ) {
        for s in stmts {
            match s {
                PyStmt::AugAssign(name, _, _) => {
                    mutable.insert(name.clone());
                }
                PyStmt::Assign(name, _) => {
                    if seen_assign.contains(name) {
                        mutable.insert(name.clone());
                    }
                    seen_assign.insert(name.clone());
                }
                PyStmt::If(_, body, orelse) => {
                    walk(body, mutable, seen_assign);
                    walk(orelse, mutable, seen_assign);
                }
                PyStmt::For(_, _, body) => walk(body, mutable, seen_assign),
                PyStmt::While(_, body) => walk(body, mutable, seen_assign),
                _ => {}
            }
        }
    }
    walk(stmts, mutable, seen_assign);
}

// ------------------------------------------------------------ top level

fn parse_annotation(src: &str) -> Ann {
    let t = src.trim();
    if t == "None" {
        return Ann::NoneLit;
    }
    if let Some(inner) = t.strip_prefix("list[") {
        if let Some(inner) = inner.strip_suffix(']') {
            return Ann::List(Box::new(parse_annotation(inner)));
        }
    }
    if is_identifier(t) {
        return Ann::Name(t.to_string());
    }
    Ann::Other
}

/// Parse `def name(p1: A, p2, ...) -> R:` header (single logical line).
fn parse_fn_header(
    text: &str,
) -> Option<(String, Vec<(String, Option<Ann>)>, Option<Ann>, String)> {
    let t = text.trim();
    let rest = t.strip_prefix("def")?;
    let rest = rest.trim_start();
    // name
    let mut end = 0usize;
    for (i, c) in rest.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let name = rest[..end].to_string();
    let rest = rest[end..].trim_start();
    let after_paren = rest.strip_prefix('(')?;
    // match parens
    let mut depth = 1i64;
    let mut in_str: Option<char> = None;
    let mut prev = '\0';
    let mut close = None;
    for (i, c) in after_paren.char_indices() {
        match in_str {
            Some(q) => {
                if c == q && prev != '\\' {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => in_str = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            },
        }
        prev = c;
    }
    let close = close?;
    let params_raw = &after_paren[..close];
    let tail = after_paren[close + 1..].trim();
    let (ann_part, suite) = split_header_suite(tail);
    let retty = if let Some(r) = ann_part.trim().strip_prefix("->") {
        Some(parse_annotation(r.trim()))
    } else {
        None
    };
    let suite = suite.trim().to_string();
    let mut params = Vec::new();
    for part in split_top_commas_vec(params_raw) {
        let p = part.trim().to_string();
        if p.is_empty() {
            continue;
        }
        if p == "/" {
            // positional-only marker: node.args.args excludes these
            params.clear();
            continue;
        }
        if p.starts_with('*') {
            // bare * / *args / **kwargs: everything from here on is
            // absent from node.args.args
            break;
        }
        // strip default value at top level
        let p = match find_assign_eq(&p) {
            Some(eq) => p[..eq].trim().to_string(),
            None => p,
        };
        let p = p.trim();
        match p.split_once(':') {
            Some((nm, ann)) => {
                params.push((nm.trim().to_string(), Some(parse_annotation(ann))))
            }
            None => params.push((p.to_string(), None)),
        }
    }
    Some((name, params, retty, suite))
}

fn parse_class_header(text: &str) -> Option<String> {
    let t = text.trim();
    let rest = t.strip_prefix("class")?.trim_start();
    let mut end = 0usize;
    for (i, c) in rest.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

fn parse_program(src: &str) -> Result<Vec<PyTop>, String> {
    let lines = logical_lines(src);
    let mut lp = LineParser { lines: &lines, pos: 0 };
    let mut out = Vec::new();
    while let Some(l) = lp.peek() {
        let indent = l.indent;
        let text = strip_comment(&l.text).trim_end().to_string();
        let t = text.trim().to_string();
        lp.pos += 1;
        if t.starts_with('@') {
            // decorator line: Python keeps it on the FunctionDef,
            // which _py_fn ignores entirely.
            continue;
        }
        if t.starts_with("def ") || t.starts_with("def\t") {
            match parse_fn_header(&t) {
                Some((name, params, retty, suite)) => {
                    let body = if suite.is_empty() {
                        lp.child_block()
                    } else {
                        lp.parse_inline_stmts(&suite, l.lineno, indent)
                    };
                    out.push(PyTop::Function(PyFn {
                        name,
                        params,
                        retty,
                        body,
                    }));
                }
                None => {
                    let _ = lp.child_block();
                    out.push(PyTop::Stmt(PyStmt::UnsupportedStmt("FunctionDef", l.lineno)));
                }
            }
            let _ = indent;
        } else if t.starts_with("class ") || t.starts_with("class\t") {
            match parse_class_header(&t) {
                Some(name) => {
                    let (_, csuite) = split_header_suite(&t);
                    if !csuite.trim().is_empty() {
                        // `class C: pass` style: no method defs possible
                        out.push(PyTop::Class(name, Vec::new()));
                        continue;
                    }
                    // methods: FunctionDef children; other class-body
                    // statements are consumed but (like Python) only
                    // method names surface.
                    let mut methods: Vec<PyFn> = Vec::new();
                    let body_indent = lp.peek().map(|x| x.indent).unwrap_or(indent + 2);
                    while let Some(nl) = lp.peek() {
                        if nl.indent < body_indent {
                            break;
                        }
                        if nl.indent > body_indent {
                            lp.pos += 1;
                            continue;
                        }
                        let nt = nl.text.trim().to_string();
                        lp.pos += 1;
                        if nt.starts_with('@') {
                            continue; // method decorator: ignored like Python
                        }
                        if nt.starts_with("def ") {
                            if let Some((mname, params, retty, suite)) = parse_fn_header(&nt) {
                                let mbody = if suite.is_empty() {
                                    lp.child_block()
                                } else {
                                    lp.parse_inline_stmts(&suite, nl.lineno, body_indent)
                                };
                                methods.push(PyFn {
                                    name: mname,
                                    params,
                                    retty,
                                    body: mbody,
                                });
                                continue;
                            }
                        }
                        // non-method class body line: consume its block
                        let _ = lp.child_block();
                    }
                    out.push(PyTop::Class(name, methods));
                }
                None => {
                    let _ = lp.child_block();
                    out.push(PyTop::Stmt(PyStmt::UnsupportedStmt("ClassDef", l.lineno)));
                }
            }
        } else {
            // generic statement at top level: reuse the stmt parser by
            // rewinding one line
            lp.pos -= 1;
            let stmts = lp.parse_stmt();
            out.extend(stmts.into_iter().map(PyTop::Stmt));
        }
    }
    Ok(out)
}

pub fn import_py(src: &str) -> Result<String, String> {
    let tops = parse_program(src)?;
    let mut out: Vec<String> =
        vec!["# generated by `rift import-py` (subset transpiler; see docs/spec.md)".to_string()];
    let mut state = TranspileState {
        mutable: HashSet::new(),
        bound: HashSet::new(),
    };
    for top in &tops {
        match top {
            PyTop::Function(f) => {
                state.mutable = HashSet::new();
                state.bound = f.params.iter().map(|(n, _)| n.clone()).collect();
                let mut seen = HashSet::new();
                collect_mutable(&f.body, &mut state.mutable, &mut seen);
                let params: Vec<String> = f
                    .params
                    .iter()
                    .map(|(n, a)| format!("{}: {}", n, py_ty(a)))
                    .collect();
                let mut body: Vec<String> = Vec::new();
                py_stmts(&f.body, 2, &mut body, &mut state);
                let ret_ty = match &f.retty {
                    Some(a) => format!(" -> {}", py_ty(&Some(a.clone()))),
                    None => String::new(),
                };
                let uses_io = body.iter().any(|ln| ln.contains("print("));
                let eff = if uses_io { " !IO" } else { "" };
                out.push(format!("fn {}({}){}{}:", f.name, params.join(", "), ret_ty, eff));
                out.extend(body);
                out.push(String::new());
            }
            PyTop::Class(name, methods) => {
                out.push(format!(
                    "# TODO(rift-import): class {} -> type (manual)",
                    name
                ));
                for m in methods {
                    let mut body: Vec<String> = Vec::new();
                    py_stmts(&m.body, 2, &mut body, &mut state);
                    out.push(format!("# method -> fn {}", m.name));
                }
                out.push(String::new());
            }
            PyTop::Stmt(s) => {
                let mut body: Vec<String> = Vec::new();
                py_stmts(std::slice::from_ref(s), 0, &mut body, &mut state);
                out.extend(body);
            }
        }
    }
    Ok(out.join("\n").trim_end().to_string() + "\n")
}
