//! Token-based refactors (v0.5 rename, v0.5.1 `add_param` /
//! `change_ret`; Rust-only — the Python engine stays frozen at
//! v0.4). Plans byte-span edits over file texts: the declaration,
//! same-module bare references, qualified `module::name`
//! references anywhere, and bare references in modules that do
//! not define their own same-named symbol (they resolve by short
//! name). Field accesses (`.name`) and other modules' qualified
//! names are left alone. Bare references in third modules are
//! rewritten only when the symbol name is defined in exactly one
//! module — with duplicate definitions short-name resolution is
//! ambiguous, and rewriting could silently rebind them. Callers
//! verify the rewritten program (whole-program check / tests /
//! prove) before writing and roll back on failure, which makes
//! the conservative scan safe: worst case is a rejected refactor
//! with diagnostics.
//!
//! `add_param` splices the new parameter into the declaration
//! and the default expression at every recognized call site in
//! one plan. `change_ret` rewrites only the declared return
//! type; body `ret`s are the caller's responsibility and the
//! verification pass reports mismatches.

use crate::lexer::{lex, TokKind, Token};
use std::collections::{HashMap, HashSet};

/// One program file's text for rename planning.
pub struct RenameFile {
    pub module: String,
    pub abspath: String,
    pub src: String,
}

/// Result of `plan_rename`: new texts for touched files only.
pub struct RenamePlan {
    pub new_srcs: Vec<(String, String)>, // (abspath, new text)
    pub edit_count: usize,
}

/// A new symbol name must lex to exactly one identifier token
/// (keywords and multi-token strings are rejected).
pub fn valid_new_name(name: &str) -> bool {
    match lex(name) {
        Ok(toks) => {
            let mut saw_ident = false;
            for t in &toks {
                match t.kind {
                    TokKind::Ident => {
                        if saw_ident || t.ident() != Some(name) {
                            return false;
                        }
                        saw_ident = true;
                    }
                    TokKind::Newline | TokKind::Eof => {}
                    _ => return false,
                }
            }
            saw_ident
        }
        Err(_) => false,
    }
}

/// Plan renaming symbol `name` of `module` to `new_name` over the
/// given file texts. `defining_modules` names every module that
/// defines its own symbol called `name` (target module included);
/// bare references are rewritten in the target module, and in
/// other modules only when this set has exactly one element (the
/// target). Errors are human-readable strings for
/// E090-style reporting by callers.
pub fn plan_rename(
    files: &[RenameFile],
    module: &str,
    name: &str,
    new_name: &str,
    defining_modules: &HashSet<String>,
) -> Result<RenamePlan, String> {
    if !valid_new_name(new_name) {
        return Err(format!("'{}' is not a valid identifier", new_name));
    }
    if new_name == name {
        return Err(format!("new name '{}' equals the old name", new_name));
    }
    let mut touched: HashMap<String, String> = HashMap::new();
    let mut edit_count = 0usize;
    for f in files {
        let toks = lex(&f.src)
            .map_err(|e| format!("{}: {} {}", f.abspath, e.code, e.msg))?;
        // Third-module bare refs: only when the definition is
        // program-unique (see module docs); with duplicate
        // definitions bare resolution is ambiguous — skip them
        // and let verification reject the rename if needed.
        let bare_ok = f.module == module
            || (defining_modules.len() == 1 && !defining_modules.contains(&f.module));
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for i in 0..toks.len() {
            if toks[i].ident() != Some(name) {
                continue;
            }
            let prev = if i >= 1 { Some(toks[i - 1].kind) } else { None };
            let prev2 = if i >= 2 { Some(toks[i - 2].kind) } else { None };
            if prev == Some(TokKind::Colon) && prev2 == Some(TokKind::Colon) {
                // `mod::name` qualified reference (`::` lexes as
                // two Colon tokens)
                let qual = if i >= 3 {
                    toks[i - 3].ident() == Some(module)
                } else {
                    false
                };
                if qual {
                    spans.push((toks[i].span.start as usize, toks[i].span.end as usize));
                }
                continue;
            }
            if prev == Some(TokKind::Dot) {
                continue; // field access / variant / std `mod.name`
            }
            if bare_ok {
                spans.push((toks[i].span.start as usize, toks[i].span.end as usize));
            }
        }
        if spans.is_empty() {
            continue;
        }
        edit_count += spans.len();
        // Splice right-to-left so earlier offsets stay valid.
        let mut out = f.src.clone();
        for (s, e) in spans.iter().rev() {
            out.replace_range(*s..*e, new_name);
        }
        touched.insert(f.abspath.clone(), out);
    }
    if edit_count == 0 {
        return Err(format!("no occurrences of '{}' found", name));
    }
    // Preserve caller file order in the result.
    let mut new_srcs: Vec<(String, String)> = Vec::new();
    for f in files {
        if let Some(text) = touched.remove(&f.abspath) {
            new_srcs.push((f.abspath.clone(), text));
        }
    }
    Ok(RenamePlan {
        new_srcs,
        edit_count,
    })
}

/// One byte-span replacement (`start == end` for an insertion).
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

fn apply_edits(src: &str, edits: &[Edit]) -> String {
    let mut sorted: Vec<&Edit> = edits.iter().collect();
    sorted.sort_by_key(|e| std::cmp::Reverse(e.start));
    let mut out = src.to_string();
    for e in sorted {
        out.replace_range(e.start..e.end, &e.text);
    }
    out
}

fn is_structural(k: TokKind) -> bool {
    matches!(k, TokKind::Newline | TokKind::Indent | TokKind::Dedent)
}

fn next_sig(toks: &[Token], mut i: usize) -> Option<usize> {
    i += 1;
    while i < toks.len() {
        if !is_structural(toks[i].kind) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn prev_sig(toks: &[Token], i: usize) -> Option<usize> {
    let mut j = i;
    while j > 0 {
        j -= 1;
        if !is_structural(toks[j].kind) {
            return Some(j);
        }
    }
    None
}

/// Index of the `)` matching the `(` at `open`.
fn match_paren(toks: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open;
    while i < toks.len() {
        match toks[i].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Find the declaration `fn <name>(...)` in one file's tokens.
/// Returns (decl_ident_idx, lparen_idx, rparen_idx). Only a
/// `KwFn` immediately followed by the name and `(` qualifies —
/// calls and fn-value references never carry the keyword.
fn find_decl(
    toks: &[Token],
    name: &str,
) -> Option<(usize, usize, usize)> {
    for i in 0..toks.len() {
        if toks[i].kind != TokKind::KwFn {
            continue;
        }
        let ni = next_sig(toks, i)?;
        if toks[ni].ident() != Some(name) {
            continue;
        }
        let li = next_sig(toks, ni)?;
        if toks[li].kind != TokKind::LParen {
            continue;
        }
        let ri = match_paren(toks, li)?;
        return Some((ni, li, ri));
    }
    None
}

/// Parse `name: Type` (optionally `@secret name: Type`): returns
/// the parameter name — the identifier right before the first
/// depth-0 colon.
fn param_name(decl: &str) -> Option<String> {
    let bytes = decl.as_bytes();
    let mut depth = 0i32;
    let mut colon = None;
    for (i, &c) in bytes.iter().enumerate() {
        match c {
            b'[' | b'(' | b'{' => depth += 1,
            b']' | b')' | b'}' => depth -= 1,
            b':' if depth == 0 => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let head = &decl[..colon?];
    head.split_whitespace().last().map(|s| s.to_string())
}

/// True when the token stream has a comma at bracket depth 0.
fn has_top_comma(toks: &[Token]) -> bool {
    let mut depth = 0i32;
    for t in toks {
        match t.kind {
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
            TokKind::RParen | TokKind::RBracket | TokKind::RBrace => depth -= 1,
            TokKind::Comma if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// Count arguments between matched parens (top-level commas + 1,
/// or 0 when empty).
fn argc_between(toks: &[Token], l: usize, r: usize) -> usize {
    let mut depth = 0i32;
    let mut commas = 0usize;
    let mut any = false;
    for t in &toks[l + 1..r] {
        if is_structural(t.kind) {
            continue;
        }
        any = true;
        match t.kind {
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
            TokKind::RParen | TokKind::RBracket | TokKind::RBrace => depth -= 1,
            TokKind::Comma if depth == 0 => commas += 1,
            _ => {}
        }
    }
    if any {
        commas + 1
    } else {
        0
    }
}

/// Does a reference-ident at `i` in file `f` resolve to the
/// target fn (same visibility rules as `plan_rename`)?
fn ref_resolves(
    toks: &[Token],
    i: usize,
    file_module: &str,
    module: &str,
    defining: &HashSet<String>,
) -> bool {
    let prev = prev_sig(toks, i);
    let prev2 = prev.and_then(|p| prev_sig(toks, p));
    if let (Some(p), Some(p2)) = (prev, prev2) {
        if toks[p].kind == TokKind::Colon && toks[p2].kind == TokKind::Colon {
            let qual = prev_sig(toks, p2).map(|q| toks[q].ident() == Some(module));
            return qual == Some(true);
        }
    }
    if let Some(p) = prev {
        if toks[p].kind == TokKind::Dot {
            return false;
        }
    }
    file_module == module
        || (defining.len() == 1 && !defining.contains(file_module))
}

/// Validate a default-expression text for `plan_add_param`:
/// lexes clean, single-line, no top-level comma (which would
/// split into two arguments at a call site).
fn valid_default(expr: &str) -> bool {
    if expr.trim().is_empty() || expr.contains('\n') {
        return false;
    }
    match lex(expr) {
        Ok(toks) => !has_top_comma(&toks),
        Err(_) => false,
    }
}

/// Validate a return-type text for `plan_change_ret`: lexes
/// clean, starts with a type name, type-ish tokens only, no
/// top-level comma.
fn valid_ret_type(ty: &str) -> bool {
    if ty.trim().is_empty() || ty.contains('\n') {
        return false;
    }
    let toks = match lex(ty) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let mut first = true;
    for t in &toks {
        if is_structural(t.kind) || t.kind == TokKind::Eof {
            continue;
        }
        if first && t.kind != TokKind::Ident {
            return false;
        }
        first = false;
        match t.kind {
            TokKind::Ident
            | TokKind::LBracket
            | TokKind::RBracket
            | TokKind::LParen
            | TokKind::RParen
            | TokKind::Comma
            | TokKind::Question
            | TokKind::At
            | TokKind::Int
            | TokKind::Float => {}
            _ => return false,
        }
    }
    !first && !has_top_comma(&toks)
}

/// Plan appending/prepending a parameter `param_decl`
/// (`name: Type`) to fn `module::name`, splicing `default_expr`
/// at every recognized call site. Turbofish calls (`name[T](..)`)
/// are not recognized; verification rejects the plan then.
#[allow(clippy::too_many_arguments)]
pub fn plan_add_param(
    files: &[RenameFile],
    module: &str,
    name: &str,
    param_decl: &str,
    default_expr: &str,
    position: &str, // "end" | "start"
    defining_modules: &HashSet<String>,
) -> Result<RenamePlan, String> {
    let pname = match param_name(param_decl) {
        Some(n) => n,
        None => {
            return Err(format!(
                "param declaration '{}' is not 'name: Type'",
                param_decl
            ))
        }
    };
    if !valid_new_name(&pname) {
        return Err(format!("'{}' is not a valid parameter name", pname));
    }
    if !valid_default(default_expr) {
        return Err(format!(
            "default expression '{}' must be a single-line expression without a top-level comma",
            default_expr
        ));
    }
    if position != "end" && position != "start" {
        return Err(format!("position must be 'end' or 'start', not '{}'", position));
    }
    let mut edit_count = 0usize;
    // Declaration file edits (insert param) + call-site edits.
    let mut per_file: Vec<(String, Vec<Edit>)> = Vec::new();
    let mut found_decl = false;
    for f in files {
        let toks = lex(&f.src)
            .map_err(|e| format!("{}: {} {}", f.abspath, e.code, e.msg))?;
        let mut edits: Vec<Edit> = Vec::new();
        let mut decl_ident: Option<usize> = None;
        if f.module == module {
            if let Some((ni, li, ri)) = find_decl(&toks, name) {
                found_decl = true;
                decl_ident = Some(ni);
                // Reject duplicate param names (approximate:
                // ident followed by ':' at depth 1).
                let mut depth = 0i32;
                for t in &toks[li..=ri] {
                    match t.kind {
                        TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                        TokKind::RParen | TokKind::RBracket | TokKind::RBrace => depth -= 1,
                        TokKind::Ident if depth == 1 => {
                            if t.ident() == Some(pname.as_str()) {
                                return Err(format!(
                                    "parameter '{}' already exists on {}::{}",
                                    pname, module, name
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                let nonempty = next_sig(&toks, li) != Some(ri);
                let (off, text) = if position == "end" {
                    let pre = if nonempty { ", " } else { "" };
                    (
                        toks[ri].span.start as usize,
                        format!("{}{}", pre, param_decl.trim()),
                    )
                } else {
                    let post = if nonempty { ", " } else { "" };
                    (
                        toks[li].span.end as usize,
                        format!("{}{}", param_decl.trim(), post),
                    )
                };
                edits.push(Edit {
                    start: off,
                    end: off,
                    text,
                });
                edit_count += 1;
            }
        }
        // Call sites.
        for i in 0..toks.len() {
            if toks[i].ident() != Some(name) {
                continue;
            }
            if decl_ident == Some(i) {
                continue;
            }
            let li = match next_sig(&toks, i) {
                Some(v) if toks[v].kind == TokKind::LParen => v,
                _ => continue,
            };
            if !ref_resolves(&toks, i, &f.module, module, defining_modules) {
                continue;
            }
            let ri = match match_paren(&toks, li) {
                Some(v) => v,
                None => continue,
            };
            let argc = argc_between(&toks, li, ri);
            let (off, text) = if position == "end" {
                let pre = if argc > 0 { ", " } else { "" };
                (
                    toks[ri].span.start as usize,
                    format!("{}{}", pre, default_expr.trim()),
                )
            } else {
                let post = if argc > 0 { ", " } else { "" };
                (
                    toks[li].span.end as usize,
                    format!("{}{}", default_expr.trim(), post),
                )
            };
            edits.push(Edit {
                start: off,
                end: off,
                text,
            });
            edit_count += 1;
        }
        if !edits.is_empty() {
            per_file.push((f.abspath.clone(), edits));
        }
    }
    if !found_decl {
        return Err(format!(
            "no declaration of '{}' in module '{}'",
            name, module
        ));
    }
    let mut by_ap: HashMap<String, Vec<Edit>> = per_file.into_iter().collect();
    let mut new_srcs: Vec<(String, String)> = Vec::new();
    for f in files {
        if let Some(edits) = by_ap.remove(&f.abspath) {
            new_srcs.push((f.abspath.clone(), apply_edits(&f.src, &edits)));
        }
    }
    Ok(RenamePlan {
        new_srcs,
        edit_count,
    })
}

/// Plan rewriting the declared return type of `module::name` to
/// `new_ret` (e.g. `u64`, `u64?`, `Result[u64, str]`). Inserts
/// `-> T` when the declaration has none. Body `ret` statements
/// are not touched — verification reports any mismatch.
pub fn plan_change_ret(
    files: &[RenameFile],
    module: &str,
    name: &str,
    new_ret: &str,
) -> Result<RenamePlan, String> {
    if !valid_ret_type(new_ret) {
        return Err(format!("'{}' is not a valid return type", new_ret));
    }
    for f in files {
        if f.module != module {
            continue;
        }
        let toks = lex(&f.src)
            .map_err(|e| format!("{}: {} {}", f.abspath, e.code, e.msg))?;
        let (_, _li, ri) = match find_decl(&toks, name) {
            Some(v) => v,
            None => continue,
        };
        // Scan the signature tail: [Arrow TYPE] [!Effects] Colon
        let mut i = ri;
        let mut edit: Option<Edit> = None;
        loop {
            i = next_sig(&toks, i).unwrap_or(toks.len());
            if i >= toks.len() {
                let off = f.src.len();
                edit = Some(Edit {
                    start: off,
                    end: off,
                    text: format!(" -> {}", new_ret.trim()),
                });
                break;
            }
            match toks[i].kind {
                TokKind::Arrow => {
                    // Type runs until depth-0 Bang / Colon.
                    let first = next_sig(&toks, i);
                    let mut depth = 0i32;
                    let mut j = i;
                    let mut last: Option<usize> = None;
                    while j < toks.len() {
                        let t = &toks[j];
                        if !is_structural(t.kind) {
                            match t.kind {
                                TokKind::LBracket | TokKind::LParen => depth += 1,
                                TokKind::RBracket | TokKind::RParen => depth -= 1,
                                TokKind::Bang | TokKind::Colon if depth == 0 => break,
                                _ => {}
                            }
                            last = Some(j);
                        }
                        j += 1;
                    }
                    match (first, last) {
                        (Some(f0), Some(l0)) => {
                            edit = Some(Edit {
                                start: toks[f0].span.start as usize,
                                end: toks[l0].span.end as usize,
                                text: new_ret.trim().to_string(),
                            });
                        }
                        _ => {
                            let off = toks[i].span.end as usize;
                            edit = Some(Edit {
                                start: off,
                                end: off,
                                text: format!(" {}", new_ret.trim()),
                            });
                        }
                    }
                    break;
                }
                TokKind::Bang => {
                    let off = toks[i].span.start as usize;
                    edit = Some(Edit {
                        start: off,
                        end: off,
                        text: format!("-> {} ", new_ret.trim()),
                    });
                    break;
                }
                TokKind::Colon => {
                    let off = toks[i].span.start as usize;
                    edit = Some(Edit {
                        start: off,
                        end: off,
                        text: format!(" -> {}", new_ret.trim()),
                    });
                    break;
                }
                _ => {
                    return Err(format!(
                        "unrecognized signature shape for {}::{} (verify manually)",
                        module, name
                    ));
                }
            }
        }
        let edit = edit.unwrap();
        let out = apply_edits(&f.src, &[edit]);
        return Ok(RenamePlan {
            new_srcs: vec![(f.abspath.clone(), out)],
            edit_count: 1,
        });
    }
    Err(format!(
        "no declaration of '{}' in module '{}'",
        name, module
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(module: &str, src: &str) -> RenameFile {
        RenameFile {
            module: module.to_string(),
            abspath: format!("/{}.rf", module),
            src: src.to_string(),
        }
    }

    fn uniq(module: &str) -> HashSet<String> {
        HashSet::from([module.to_string()])
    }

    #[test]
    fn add_param_end_splices_decl_and_calls() {
        let files = vec![
            file(
                "main",
                "fn scale(x: u64) -> u64:\n  ret x * 2\n\nfn main() !IO:\n  print(scale(21))\n  print(scale(10))\n",
            ),
            file("util", "fn helper() -> u64:\n  ret scale(5)\n"),
        ];
        let plan = plan_add_param(&files, "main", "scale", "factor: u64", "3", "end", &uniq("main"))
            .expect("plan");
        assert_eq!(plan.edit_count, 4);
        let main_src = &plan.new_srcs[0].1;
        assert!(main_src.contains("fn scale(x: u64, factor: u64)"), "{}", main_src);
        assert!(main_src.contains("scale(21, 3)"), "{}", main_src);
        assert!(main_src.contains("scale(10, 3)"), "{}", main_src);
        assert!(plan.new_srcs[1].1.contains("scale(5, 3)"), "{}", plan.new_srcs[1].1);
    }

    #[test]
    fn add_param_start_and_recursion() {
        let files = vec![file(
            "m",
            "fn f(n: u64) -> u64:\n  if n == 0:\n    ret 0\n  ret f(n - 1) + 1\n",
        )];
        let plan = plan_add_param(&files, "m", "f", "acc: u64", "0", "start", &uniq("m"))
            .expect("plan");
        let src = &plan.new_srcs[0].1;
        assert!(src.contains("fn f(acc: u64, n: u64)"), "{}", src);
        assert!(src.contains("f(0, n - 1)"), "recursive call {:?}", src);
        assert_eq!(plan.edit_count, 2);
    }

    #[test]
    fn add_param_rejects_duplicates_and_bad_defaults() {
        let files = vec![file("m", "fn f(x: u64) -> u64:\n  ret x\n")];
        assert!(plan_add_param(&files, "m", "f", "x: u64", "0", "end", &uniq("m")).is_err());
        assert!(plan_add_param(&files, "m", "f", "y: u64", "1, 2", "end", &uniq("m")).is_err());
        assert!(plan_add_param(&files, "m", "f", "y: u64", "", "end", &uniq("m")).is_err());
        assert!(plan_add_param(&files, "m", "f", "y", "0", "end", &uniq("m")).is_err());
        assert!(plan_add_param(&files, "m", "nope", "y: u64", "0", "end", &uniq("m")).is_err());
    }

    #[test]
    fn change_ret_replaces_and_inserts() {
        let files = vec![file("m", "fn f() -> u64:\n  ret 5\n")];
        let plan = plan_change_ret(&files, "m", "f", "i64").expect("plan");
        assert!(plan.new_srcs[0].1.contains("fn f() -> i64:"), "{}", plan.new_srcs[0].1);

        let files = vec![file("m", "fn f() !IO:\n  print(1)\n")];
        let plan = plan_change_ret(&files, "m", "f", "u64?").expect("plan");
        assert!(plan.new_srcs[0].1.contains("fn f() -> u64? !IO:"), "{}", plan.new_srcs[0].1);

        let files = vec![file("m", "fn f():\n  ret 1\n")];
        let plan = plan_change_ret(&files, "m", "f", "Result[u64, str]").expect("plan");
        assert!(
            plan.new_srcs[0].1.contains("fn f() -> Result[u64, str]:"),
            "{}",
            plan.new_srcs[0].1
        );

        assert!(plan_change_ret(&files, "m", "f", "u64, str").is_err());
        assert!(plan_change_ret(&files, "m", "f", "").is_err());
        assert!(plan_change_ret(&files, "m", "gone", "u64").is_err());
    }
}
