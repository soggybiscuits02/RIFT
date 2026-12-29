//! Dialect tolerance: Python/TS-accented RIFT -> canonical RIFT.
//!
//! Mirror of Python `rift/dialect.py` (same algorithm): the loader
//! retries parsing on a deterministically normalized source when
//! the raw source fails to parse; `--fix`/auto_fix write the
//! canonical text back. Token swaps are length-preserving; colon
//! insertion appends at end-of-line; `elif` restructuring is
//! fallback-only. Canonical programs are never rewritten (the
//! normalizer only runs on parse failure).

use crate::ast::FileAst;
use crate::parser::{parse_source, SourceError};

const COLON_KEYWORDS: [&str; 14] = [
    "if", "elif", "else", "for", "while", "fn", "test", "prop", "verify", "match",
    "enum", "type", "extern", "async",
];

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}
fn is_ident_cont(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// One pass over the bytes applying length-preserving token swaps
/// outside strings/comments. Returns (out, line_info) with
/// line_info[idx] = (starts_in_string, bracket_depth, comment_off).
fn scan(src: &[u8]) -> (Vec<u8>, Vec<(bool, i32, Option<usize>)>) {
    let mut out = src.to_vec();
    let n = src.len();
    let mut i = 0usize;
    let mut line = 0usize;
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut info: Vec<(bool, i32, Option<usize>)> = vec![(false, 0, None)];
    while i < n {
        let c = src[i];
        if in_str {
            if src[i..].starts_with(b"\"\"\"") {
                in_str = false;
                i += 3;
                continue;
            }
            if c == b'\n' {
                i += 1;
                line += 1;
                info.push((true, depth, None));
                continue;
            }
            i += 1;
            continue;
        }
        if c == b'\n' {
            i += 1;
            line += 1;
            info.push((false, depth, None));
            continue;
        }
        if c == b'#' {
            info[line].2 = Some(i);
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'"' {
            if src[i..].starts_with(b"\"\"\"") {
                in_str = true;
                i += 3;
                continue;
            }
            i += 1;
            while i < n {
                let ch = src[i];
                if ch == b'\\' {
                    i += 2;
                    continue;
                }
                if ch == b'"' {
                    i += 1;
                    break;
                }
                if ch == b'\n' {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == b'(' || c == b'[' || c == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if c == b')' || c == b']' || c == b'}' {
            depth -= 1;
            i += 1;
            continue;
        }
        if is_ident_start(c) {
            let mut j = i + 1;
            while j < n && is_ident_cont(src[j]) {
                j += 1;
            }
            let word = &src[i..j];
            let prev = if i > 0 { src[i - 1] } else { b' ' };
            if prev != b'.' {
                if word == b"def" {
                    let mut k = j;
                    while k < n && src[k] == b' ' {
                        k += 1;
                    }
                    let mut m = k;
                    while m < n && is_ident_cont(src[m]) {
                        m += 1;
                    }
                    if m > k {
                        let mut p = m;
                        while p < n && src[p] == b' ' {
                            p += 1;
                        }
                        if p < n && src[p] == b'(' {
                            out[i..j].copy_from_slice(b"fn ");
                        }
                    }
                } else if word == b"return" {
                    if j >= n || matches!(src[j], b' ' | b'\t' | b'\n') {
                        out[i..j].copy_from_slice(b"ret   ");
                    }
                } else if word == b"null" {
                    out[i..j].copy_from_slice(b"None");
                } else if word == b"True" {
                    out[i..j].copy_from_slice(b"true");
                } else if word == b"False" {
                    out[i..j].copy_from_slice(b"false");
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    (out, info)
}

fn indent_of(s: &str) -> usize {
    s.len() - s.trim_start_matches(' ').len()
}

fn first_word(s: &str) -> String {
    let t = s.trim_start_matches(' ');
    let mut w = String::new();
    for ch in t.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            w.push(ch);
        } else {
            break;
        }
    }
    w
}

fn colon_pass(text: &str) -> String {
    let (_, info) = scan(text.as_bytes());
    let lines: Vec<&str> = text.split('\n').collect();
    let mut offsets: Vec<usize> = Vec::new();
    let mut pos = 0usize;
    for ln in &lines {
        offsets.push(pos);
        pos += ln.len() + 1;
    }
    let meta = |idx: usize| info.get(idx).copied().unwrap_or((false, 0, None));
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let (starts_str, depth0, cstart) = meta(idx);
        let trimmed = line.trim();
        if starts_str
            || depth0 > 0
            || trimmed.is_empty()
            || line.trim_start_matches(' ').starts_with('#')
        {
            out.push(line.to_string());
            continue;
        }
        if !COLON_KEYWORDS.contains(&first_word(line).as_str()) {
            out.push(line.to_string());
            continue;
        }
        let code_end = match cstart {
            Some(cs) => cs - offsets[idx],
            None => line.len(),
        };
        let code = line[..code_end].trim_end();
        if code.is_empty()
            || code.ends_with(':')
            || ",([+-*/%=<>!&|?.\\".contains(code.chars().last().unwrap())
        {
            out.push(line.to_string());
            continue;
        }
        let ind = indent_of(line);
        let mut nxt: Option<usize> = None;
        for j in (idx + 1)..lines.len() {
            if lines[j].trim().is_empty() {
                continue;
            }
            nxt = Some(j);
            break;
        }
        match nxt {
            Some(j)
                if !meta(j).0 && indent_of(lines[j]) > ind =>
            {
                let cut = code.len();
                out.push(format!("{}:{}", &line[..cut], &line[cut..]));
            }
            _ => out.push(line.to_string()),
        }
    }
    out.join("\n")
}

fn is_else_if(s: &str) -> bool {
    let t = s.trim_start_matches(' ');
    if !t.starts_with("else") {
        return false;
    }
    let rest = t[4..].trim_start_matches(' ');
    if !rest.starts_with("if") {
        return false;
    }
    match rest[2..].chars().next() {
        None => true,
        Some(ch) => !(ch.is_alphanumeric() || ch == '_'),
    }
}

/// One restructuring pass: transforms the first elif-chain found
/// (outermost first). Returns Some(new_text) when changed.
fn elif_once(text: &str) -> Option<String> {
    let (_, info) = scan(text.as_bytes());
    let lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
    let meta = |idx: usize| -> (bool, i32) {
        info.get(idx)
            .map(|(a, b, _)| (*a, *b))
            .unwrap_or((false, 0))
    };
    let block_end = |mut i: usize, base: usize| -> usize {
        while i < lines.len() {
            if lines[i].trim().is_empty() {
                i += 1;
                continue;
            }
            if meta(i).0 {
                i += 1;
                continue;
            }
            if indent_of(&lines[i]) > base {
                i += 1;
                continue;
            }
            break;
        }
        i
    };
    let is_chain_header = |idx: usize, base: usize| -> bool {
        if indent_of(&lines[idx]) != base {
            return false;
        }
        let (s, d) = meta(idx);
        if s || d > 0 {
            return false;
        }
        let fw = first_word(&lines[idx]);
        fw == "elif" || fw == "else" || is_else_if(&lines[idx])
    };

    let mut i = 0usize;
    while i < lines.len() {
        let (s, d) = meta(i);
        if s || d > 0 || first_word(&lines[i]) != "if" {
            i += 1;
            continue;
        }
        let base = indent_of(&lines[i]);
        let j = block_end(i + 1, base);
        if j >= lines.len() || !is_chain_header(j, base) {
            i += 1;
            continue;
        }
        // collect the whole chain
        let mut headers: Vec<usize> = vec![i];
        let mut k = j;
        loop {
            headers.push(k);
            k = block_end(k + 1, base);
            if k < lines.len() && is_chain_header(k, base) {
                if first_word(&lines[k]) == "else" && !is_else_if(&lines[k]) {
                    headers.push(k);
                    k = block_end(k + 1, base);
                    break;
                }
                continue;
            }
            break;
        }
        let mut out: Vec<String> = lines[..i].to_vec();
        for (hj, hidx) in headers.iter().enumerate() {
            let hidx = *hidx;
            let hdr = &lines[hidx];
            let blk_end = block_end(hidx + 1, base);
            let blk = &lines[hidx + 1..blk_end];
            if hj == 0 {
                out.push(hdr.clone());
                out.extend(blk.iter().cloned());
                continue;
            }
            let fw = first_word(hdr);
            let shift: usize;
            if fw == "else" && !is_else_if(hdr) {
                let suffix = match hdr.find('#') {
                    Some(p) => format!(" {}", &hdr[p..]),
                    None => String::new(),
                };
                out.push(format!(
                    "{}{}",
                    " ".repeat(base + 2 * (hj - 1)),
                    format!("else:{}", suffix)
                ));
                shift = 2 * (hj - 1);
            } else {
                out.push(format!("{}else:", " ".repeat(base + 2 * (hj - 1))));
                let t = hdr.trim_start_matches(' ');
                let new_hdr = if fw == "elif" {
                    format!("if{}", &t[4..])
                } else {
                    t[4..].trim_start_matches(' ').to_string()
                };
                out.push(format!("{}{}", " ".repeat(base + 2 * hj), new_hdr));
                shift = 2 * hj;
            }
            let pad = " ".repeat(shift);
            for bl in blk {
                if bl.trim().is_empty() {
                    out.push(bl.clone());
                } else {
                    out.push(format!("{}{}", pad, bl));
                }
            }
        }
        out.extend(lines[k..].iter().cloned());
        return Some(out.join("\n"));
    }
    None
}

fn elif_pass(text: &str) -> String {
    let mut cur = text.to_string();
    for _ in 0..16 {
        match elif_once(&cur) {
            Some(next) => cur = next,
            None => break,
        }
    }
    cur
}

/// Dialect-normalize `src`. Preserving mode: token swaps + colon
/// insertion. Full mode additionally restructures elif chains.
pub fn normalize_source(src: &str, full: bool) -> String {
    let (out_b, _) = scan(src.as_bytes());
    let text = String::from_utf8_lossy(&out_b).into_owned();
    let text = colon_pass(&text);
    if full {
        elif_pass(&text)
    } else {
        text
    }
}

/// parse_source with dialect fallback: raw -> preserving -> full.
/// Re-raises the original error when all attempts fail.
pub fn parse_source_dialect(
    src: &str,
    module: &str,
    file: &str,
) -> Result<FileAst, SourceError> {
    match parse_source(src, module, file) {
        Ok(f) => Ok(f),
        Err(e1) => {
            let mid = normalize_source(src, false);
            match parse_source(&mid, module, file) {
                Ok(f) => Ok(f),
                Err(_) => {
                    let full = normalize_source(src, true);
                    match parse_source(&full, module, file) {
                        Ok(f) => Ok(f),
                        Err(_) => Err(e1),
                    }
                }
            }
        }
    }
}

/// The text the loader would have used (raw -> preserving -> full),
/// for --fix/auto_fix write paths. Identity when raw parses.
pub fn normalize_for_fix(src: &str, module: &str, file: &str) -> String {
    if parse_source(src, module, file).is_ok() {
        return src.to_string();
    }
    let mid = normalize_source(src, false);
    if parse_source(&mid, module, file).is_ok() {
        return mid;
    }
    normalize_source(src, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIALECT: &str = "def classify(x: i64) -> str\n  if x < 0\n    return \"neg\"\n  elif x == 0\n    return \"zero\"\n  else\n    return \"big\"\n";

    #[test]
    fn dialect_parses_full() {
        let f = parse_source_dialect(DIALECT, "main", "main.rf").expect("dialect parses");
        assert_eq!(f.items.len(), 1);
    }

    #[test]
    fn full_restructure_shape() {
        let out = normalize_source(DIALECT, true);
        assert!(out.contains("classify(x: i64) -> str:"), "{}", out);
        assert!(out.contains("else:\n    if x == 0:"), "{}", out);
        assert!(!out.contains("elif"), "{}", out);
        assert!(!out.contains("return"), "{}", out);
    }

    #[test]
    fn strings_untouched() {
        let src = "fn f() -> str:\n  ret \"def return null True elif\"\n";
        assert_eq!(normalize_source(src, true), src);
    }

    #[test]
    fn canonical_identity() {
        let src = "fn f(x: i64) -> i64:\n  if x < 0:\n    ret 0 - x\n  ret x\n";
        assert_eq!(normalize_source(src, false), src);
        assert_eq!(normalize_for_fix(src, "main", "main.rf"), src);
    }

    #[test]
    fn errors_preserved_when_unfixable() {
        let r = parse_source_dialect("fn f(:\n", "main", "main.rf");
        assert!(r.is_err());
    }
}
