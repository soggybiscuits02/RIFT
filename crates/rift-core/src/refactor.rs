//! Token-based rename refactor (v0.5, Rust-only; the Python
//! engine stays frozen at v0.4). Plans byte-span edits over file
//! texts: the declaration, same-module bare references, qualified
//! `module::name` references anywhere, and bare references in
//! modules that do not define their own same-named symbol (they
//! resolve by short name). Field accesses (`.name`) and other
//! modules' qualified names are left alone. Bare references in
//! third modules are rewritten only when the symbol name is
//! defined in exactly one module — with duplicate definitions
//! short-name resolution is ambiguous, and renaming could
//! silently rebind them. Callers verify the
//! rewritten program (whole-program check / tests) before writing
//! and roll back on failure, which makes the conservative scan
//! safe: worst case is a rejected rename with diagnostics.

use crate::lexer::{lex, TokKind};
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
