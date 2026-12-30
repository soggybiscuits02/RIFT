//! `rift bindgen` — C header -> Rift `extern fn` declarations.
//! Rust transcription of `src/rift/bindgen.py` (byte-identical
//! output): simple top-level C prototypes become FFI declarations
//! the Tier-0 checker accepts; anything the mapper cannot express
//! faithfully becomes a `# TODO(rift-bindgen)` comment — never a
//! guessed signature.


/// Python `s[:60]` (chars, not bytes).
fn take60(s: &str) -> &str {
    match s.char_indices().nth(60) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn base_type(base: &str) -> Option<&'static str> {
    Some(match base {
        "int8_t" | "int16_t" | "signed char" | "short" | "short int" | "int32_t"
        | "int" | "signed int" | "signed" | "char" => "i32",
        "uint8_t" | "uint16_t" | "unsigned char" | "unsigned short"
        | "unsigned short int" | "uint32_t" | "unsigned" | "unsigned int" => "u32",
        "int64_t" | "long long" | "long long int" | "long" | "long int"
        | "signed long" => "i64",
        "uint64_t" | "unsigned long long" | "unsigned long long int"
        | "unsigned long" | "unsigned long int" | "uintptr_t" => "u64",
        "float" => "f32",
        "double" => "f64",
        "bool" | "_Bool" => "bool",
        "size_t" => "u64",
        "ssize_t" | "ptrdiff_t" | "intptr_t" => "i64",
        _ => return None,
    })
}

fn is_base_word(w: &str) -> bool {
    base_type(w).is_some()
}

const RIFT_KEYWORDS: &[&str] = &[
    "fn", "let", "mut", "type", "enum", "if", "else", "for", "in", "match", "ret",
    "use", "pub", "test", "prop", "req", "ens", "with", "as", "await", "where",
    "own", "verify", "old", "while", "assert", "extern", "async", "par",
];

const STRIP_WORDS: &[&str] = &[
    "const", "volatile", "restrict", "__restrict", "__restrict__", "__const",
    "__const__", "__volatile__", "extern", "__extern", "__inline", "__inline__",
    "__stdcall", "__cdecl", "__fastcall", "API_ENTRY", "__declspec",
];

fn strip_comments(text: &str) -> String {
    // re.sub(r"/\*.*?\*/", " ", flags=re.S), then re.sub(r"//[^\n]*", "")
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("/*") {
            Some(start) => {
                out.push_str(&rest[..start]);
                let after = &rest[start + 2..];
                match after.find("*/") {
                    Some(end) => {
                        out.push(' ');
                        rest = &after[end + 2..];
                    }
                    None => {
                        out.push_str(&rest[start..]);
                        return strip_line_comments(&out);
                    }
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    strip_line_comments(&out)
}

fn strip_line_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("//") {
            Some(start) => {
                out.push_str(&rest[..start]);
                let after = &rest[start + 2..];
                match after.find('\n') {
                    Some(nl) => {
                        rest = &after[nl..];
                    }
                    None => break,
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

fn strip_preprocessor(text: &str) -> String {
    text.split('\n')
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn remove_brace_blocks(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0i64;
    let mut removed = 0usize;
    for ch in text.chars() {
        match ch {
            '{' => {
                if depth == 0 {
                    removed += 1;
                }
                depth += 1;
                out.push(' ');
            }
            '}' => {
                depth -= 1;
                out.push(' ');
            }
            _ => {
                if depth == 0 {
                    out.push(ch);
                } else {
                    out.push(' ');
                }
            }
        }
    }
    (out, removed)
}

fn clean_type(raw: &str) -> String {
    // re.sub(r"__attribute__\s*\(\(.*?\)\)", " ", flags=re.S)
    let mut s = remove_attribute(raw);
    // re.sub(r"__declspec\s*\(.*?\)", " ")
    s = remove_declspec(&s);
    s.split_whitespace()
        .filter(|w| !STRIP_WORDS.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn remove_attribute(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("__attribute__") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "__attribute__".len()..];
        let after_ws = after.trim_start();
        if let Some(inner) = after_ws.strip_prefix("((") {
            match inner.find("))") {
                Some(end) => {
                    out.push(' ');
                    rest = &inner[end + 2..];
                    continue;
                }
                None => {
                    out.push_str(&rest[pos..]);
                    return out;
                }
            }
        }
        out.push_str("__attribute__");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn remove_declspec(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("__declspec") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "__declspec".len()..];
        let after_ws = after.trim_start();
        if let Some(inner) = after_ws.strip_prefix('(') {
            match inner.find(')') {
                Some(end) => {
                    out.push(' ');
                    rest = &inner[end + 1..];
                    continue;
                }
                None => {
                    out.push_str(&rest[pos..]);
                    return out;
                }
            }
        }
        out.push_str("__declspec");
        rest = after;
    }
    out.push_str(rest);
    out
}

type Aliases = Vec<(String, String)>;

fn alias_get<'a>(aliases: &'a Aliases, name: &str) -> Option<&'a str> {
    aliases.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn alias_set(aliases: &mut Aliases, name: &str, ty: &str) {
    if let Some(slot) = aliases.iter_mut().rev().find(|(k, _)| k == name) {
        slot.1 = ty.to_string();
    } else {
        aliases.push((name.to_string(), ty.to_string()));
    }
}

/// Map (base words, star count) -> Rift type name or None.
fn map_type(base: &str, stars: usize, aliases: &Aliases) -> Option<String> {
    if stars >= 2 {
        return Some("Ptr".to_string());
    }
    if stars == 1 {
        if base == "char" {
            return Some("str".to_string());
        }
        return Some("Ptr".to_string());
    }
    if base == "void" {
        return Some("void".to_string());
    }
    if let Some(t) = base_type(base) {
        return Some(t.to_string());
    }
    if let Some(t) = alias_get(aliases, base) {
        return Some(t.to_string());
    }
    None
}

/// -> Some((name, rift_type)) or None(reason) with name None marker:
/// mirrors Python's (name, ty) / (None, reason) pairs via Result.
fn parse_param(
    text: &str,
    aliases: &Aliases,
    idx: usize,
) -> Result<(String, String), String> {
    let p_trim = text.trim();
    if p_trim.is_empty() {
        // Python returns (argN, None) here (unreachable via
        // _split_params, which drops blank parts); the caller would
        // format the type as "None". Mirrored faithfully.
        return Ok((format!("arg{}", idx), "None".to_string()));
    }
    if p_trim == "..." {
        return Err("varargs".to_string());
    }
    if p_trim.contains('(') {
        return Err("function-pointer parameter".to_string());
    }
    let mut p = p_trim.to_string();
    let is_array = p.ends_with(']');
    if is_array {
        let t = p.trim_end();
        if let Some(b) = t.rfind('[') {
            if !t[b + 1..t.len() - 1].contains(']') {
                p = t[..b].trim_end().to_string();
            }
        }
    }
    let mut stars = p.matches('*').count();
    let p_nostar: String = p.chars().map(|c| if c == '*' { ' ' } else { c }).collect();
    let words: Vec<&str> = p_nostar.split_whitespace().collect();
    if words.is_empty() {
        return Err("unnamed pointer parameter".to_string());
    }
    let joined = words.join(" ");
    let (name, base_raw) =
        if words.len() >= 2
            && !is_base_word(words[words.len() - 1])
            && alias_get(aliases, words[words.len() - 1]).is_none()
            && !(words.len() == 2 && is_base_word(&joined))
        {
            (
                words[words.len() - 1].to_string(),
                words[..words.len() - 1].join(" "),
            )
        } else {
            (format!("arg{}", idx), joined.clone())
        };
    let base = clean_type(&base_raw);
    if is_array {
        stars = stars.max(1);
    }
    let rt = map_type(&base, stars, aliases);
    match rt {
        Some(rt) if rt != "void" => {
            let name = if RIFT_KEYWORDS.contains(&name.as_str()) {
                format!("{}_", name)
            } else {
                name
            };
            Ok((name, rt))
        }
        _ => Err(format!("parameter type '{}{}'", base, "*".repeat(stars))),
    }
}

fn split_params(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i64;
    let mut cur = String::new();
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if ch == ',' && depth == 0 {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

fn handle_typedef(s: &str, aliases: &mut Aliases, out: &mut Vec<String>) {
    let body = s["typedef".len()..].trim();
    if body.contains('(') {
        out.push(format!(
            "# TODO(rift-bindgen): function-pointer typedef skipped: {}",
            take60(&body)
        ));
        return;
    }
    let stars = body.matches('*').count();
    let replaced = body.replace('*', " ");
    let words: Vec<&str> = replaced.split_whitespace().collect();
    if words.len() < 2 {
        return;
    }
    let name = words[words.len() - 1];
    let base = clean_type(&words[..words.len() - 1].join(" "));
    if stars >= 1
        || base.starts_with("struct ")
        || base.starts_with("enum ")
        || base.starts_with("union ")
    {
        alias_set(aliases, name, "Ptr");
        return;
    }
    if let Some(rt) = map_type(&base, 0, aliases) {
        if rt != "void" {
            alias_set(aliases, name, &rt);
        }
    }
}

fn handle_prototype(s: &str, aliases: &Aliases) -> String {
    // re.match(r"^(.*?)\**\s*([A-Za-z_]\w*)\s*\((.*)\)\s*$", s, re.S)
    let todo_unparsed = || {
        format!(
            "# TODO(rift-bindgen): unparsed declaration skipped: {}",
            take60(&s)
        )
    };
    if !s.ends_with(')') {
        return todo_unparsed();
    }
    let open = match s.find('(') {
        Some(o) => o,
        None => return todo_unparsed(),
    };
    // name = identifier immediately before '(' (spaces allowed)
    let bytes = s.as_bytes();
    let mut name_end = open;
    while name_end > 0 && bytes[name_end - 1] == b' ' {
        name_end -= 1;
    }
    let mut name_start = name_end;
    while name_start > 0
        && (bytes[name_start - 1].is_ascii_alphanumeric() || bytes[name_start - 1] == b'_')
    {
        name_start -= 1;
    }
    if name_start == name_end
        || !(bytes[name_start].is_ascii_alphabetic() || bytes[name_start] == b'_')
    {
        return todo_unparsed();
    }
    let name = &s[name_start..name_end];
    let params_raw_full = &s[open + 1..s.len() - 1];
    let ret_raw = &s[..name_start];
    if RIFT_KEYWORDS.contains(&name) {
        return format!(
            "# TODO(rift-bindgen): '{}' is a Rift keyword: {}",
            name,
            take60(&s)
        );
    }
    let ret_stars = s[..name_start].matches('*').count();
    let ret_base = clean_type(&ret_raw.replace('*', " "));
    let ret_trim = ret_raw.trim();
    if ret_trim.starts_with("static")
        || ret_trim.starts_with("inline")
        || contains_word(ret_raw, "static")
    {
        return format!(
            "# TODO(rift-bindgen): static/inline function cannot be bound: {}",
            name
        );
    }
    let params_raw = params_raw_full.trim();
    let mut fparams: Vec<String> = Vec::new();
    if !params_raw.is_empty() && params_raw != "void" {
        for (i, p) in split_params(params_raw).iter().enumerate() {
            match parse_param(p, aliases, i) {
                Ok((pname, pty)) => fparams.push(format!("{}: {}", pname, pty)),
                Err(reason) => {
                    return format!(
                        "# TODO(rift-bindgen): {} skipped ({} in parameter {})",
                        name,
                        reason,
                        i + 1
                    );
                }
            }
        }
    }
    let ret = map_type(&ret_base, ret_stars, aliases);
    let ret = match ret {
        Some(r) => r,
        None => {
            return format!(
                "# TODO(rift-bindgen): {} skipped (return type '{}') — struct-by-value or unknown; wrap in a C shim returning Ptr",
                name, ret_base
            );
        }
    };
    let mut sig = format!("extern fn {}({})", name, fparams.join(", "));
    if ret != "void" {
        sig += &format!(" -> {}", ret);
    }
    sig += " !Unsafe";
    sig
}

fn contains_word(hay: &str, word: &str) -> bool {
    // re.search(rf"\b{word}\b", hay)
    let is_w = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let hb = hay.as_bytes();
    let mut i = 0;
    while i + word.len() <= hb.len() {
        if &hay[i..i + word.len()] == word
            && (i == 0 || !is_w(hb[i - 1]))
            && (i + word.len() == hb.len() || !is_w(hb[i + word.len()]))
        {
            return true;
        }
        i += 1;
    }
    false
}

/// C header text -> Rift source with extern fn declarations.
pub fn bindgen_header(text: &str, source_name: &str) -> String {
    let text = strip_comments(text);
    let text = strip_preprocessor(&text);
    let (text, n_blocks) = remove_brace_blocks(&text);
    let mut aliases: Aliases = Vec::new();
    let mut out: Vec<String> = vec![
        format!("# generated by rift bindgen from {} — review before use", source_name),
        "# types: char* -> str, other pointers -> Ptr (opaque); double-pointers/out-params need a C shim".to_string(),
    ];
    if n_blocks > 0 {
        out.push(format!(
            "# TODO(rift-bindgen): {} brace block(s) removed (struct/enum bodies, function definitions) — bind those by hand if needed",
            n_blocks
        ));
    }
    for stmt in text.split(';') {
        let s = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
        if s.is_empty() {
            continue;
        }
        if s.starts_with("typedef") {
            handle_typedef(&s, &mut aliases, &mut out);
            continue;
        }
        out.push(handle_prototype(&s, &aliases));
    }
    out.join("\n") + "\n"
}
