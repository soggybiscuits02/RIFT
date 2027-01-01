//! Content-addressed item store (docs/rust-port.md §3.6) — transcription
//! of `store.py`. Top-level items start at column 0 in canonical
//! RIFT, so symbol byte-spans are exact and patching by symbol with
//! an expected-hash guard (E090) avoids line/indentation corruption.

use crate::hash::short_hash;
use crate::lexer::{lex, LexError, TokKind};
use std::collections::{BTreeSet, HashMap, HashSet};

pub use crate::hash::content_hash as store_content_hash;
pub use crate::hash::short_hash as store_short_hash;

#[derive(Debug, Clone, PartialEq)]
pub struct IndexedItem {
    pub symbol: String, // "mod::name"
    pub module: String,
    pub file: String, // display path
    pub abspath: String,
    pub kind: String, // fn|type|enum|test
    pub name: String,
    pub signature: String, // header (+contracts) only
    pub full_source: String,
    pub byte_span: (u32, u32), // (start, end) UTF-8 byte offsets
    pub ast_hash: String,
    pub deps: BTreeSet<String>,
}

/// Python `KeyError` messages from slice/patch (E090/E091).
#[derive(Debug, Clone, PartialEq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for StoreError {}

#[derive(Debug)]
pub enum PatchError {
    Lex(LexError),
    Key(String),
    Io(String),
}

impl PatchError {
    pub fn key_msg(&self) -> Option<&str> {
        match self {
            PatchError::Key(s) => Some(s),
            _ => None,
        }
    }
}

/// Order-preserving item store mirroring Python dict semantics:
/// `files` keeps first-insertion order per abspath; `items` keeps
/// insertion order (re-indexing a file moves its items to the end).
#[derive(Debug, Default)]
pub struct ItemStore {
    pub files: HashMap<String, String>,
    pub file_order: Vec<String>,
    pub display: HashMap<String, String>,
    pub items: Vec<IndexedItem>,
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' })
        .collect()
}

fn token_value_is(tok: &crate::lexer::Token, word: &str) -> bool {
    match &tok.value {
        Some(crate::lexer::TokenValue::Str(s)) => s == word,
        _ => false,
    }
}

impl ItemStore {
    pub fn new() -> Self {
        ItemStore::default()
    }

    fn files_insert(&mut self, abspath: &str, src: &str) {
        if !self.files.contains_key(abspath) {
            self.file_order.push(abspath.to_string());
        }
        self.files.insert(abspath.to_string(), src.to_string());
    }

    pub fn index_file(
        &mut self,
        module: &str,
        display: &str,
        abspath: &str,
        src: &str,
    ) -> Result<(), LexError> {
        let toks = lex(src)?;
        let bsrc = src.as_bytes();
        self.files_insert(abspath, src);
        self.display.insert(abspath.to_string(), display.to_string());
        self.items.retain(|it| it.abspath != abspath);
        let mut depth: i64 = 0;
        let mut i: usize = 0;
        while i < toks.len() {
            let t = &toks[i];
            match t.kind {
                TokKind::Indent => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                TokKind::Dedent => {
                    depth = (depth - 1).max(0);
                    i += 1;
                    continue;
                }
                _ => {}
            }
            if t.kind == TokKind::KwUse && depth == 0 {
                while i < toks.len() && toks[i].kind != TokKind::Newline {
                    i += 1;
                }
                i += 1;
                continue;
            }
            let is_item_start = (depth == 0
                && matches!(
                    t.kind,
                    TokKind::At
                        | TokKind::KwPub
                        | TokKind::KwFn
                        | TokKind::KwType
                        | TokKind::KwEnum
                        | TokKind::KwTest
                        | TokKind::KwProp
                ))
                || (depth == 0
                    && t.kind == TokKind::Ident
                    && matches!(t.ident(), Some("verify") | Some("extern")));
            if is_item_start {
                i = self.index_item(&toks, i, module, display, abspath, bsrc);
                continue;
            }
            i += 1;
        }
        Ok(())
    }

    fn index_item(
        &mut self,
        toks: &[crate::lexer::Token],
        idx: usize,
        module: &str,
        display: &str,
        abspath: &str,
        bsrc: &[u8],
    ) -> usize {
        let item_start = toks[idx].span.start as usize;
        let is_extern =
            toks[idx].kind == TokKind::Ident && toks[idx].ident() == Some("extern");
        let mut kind = "fn".to_string();
        let mut name = String::new();
        let mut refs: BTreeSet<String> = BTreeSet::new();
        let mut sig_end = item_start;
        let mut found_body = false;
        let mut j = idx;
        while j < toks.len() {
            let tk = &toks[j];
            if tk.kind == TokKind::KwFn {
                kind = "fn".to_string();
            } else if tk.kind == TokKind::KwType {
                kind = "type".to_string();
            } else if tk.kind == TokKind::KwEnum {
                kind = "enum".to_string();
            } else if matches!(tk.kind, TokKind::KwTest | TokKind::KwProp)
                || (tk.kind == TokKind::Ident && tk.ident() == Some("verify"))
            {
                kind = "test".to_string();
            } else if tk.kind == TokKind::Ident {
                let word = tk.ident().unwrap_or("").to_string();
                if name.is_empty()
                    && j > 0
                    && matches!(
                        toks[j - 1].kind,
                        TokKind::KwFn | TokKind::KwType | TokKind::KwEnum
                    )
                {
                    name = word;
                } else {
                    refs.insert(word);
                }
            } else if (tk.kind == TokKind::Str
                && name.is_empty()
                && j > 0
                && matches!(toks[j - 1].kind, TokKind::KwTest | TokKind::KwProp))
                || (tk.kind == TokKind::Str
                    && name.is_empty()
                    && j > 1
                    && token_value_is(&toks[j - 2], "verify"))
            {
                // NOTE: operator precedence above mirrors Python exactly:
                // (Str && !name && prev-in-test/prop) || (Str && !name && toks[j-2].value=="verify")
                name = format!("test_{}", safe_name(tk.str_value().unwrap_or("")));
            } else if tk.kind == TokKind::Colon
                && j + 2 < toks.len()
                && toks[j + 1].kind == TokKind::Newline
                && toks[j + 2].kind == TokKind::Indent
            {
                sig_end = tk.span.start as usize;
                found_body = true;
                j += 2;
                break;
            } else if tk.kind == TokKind::Newline && is_extern {
                sig_end = tk.span.end as usize;
                j += 1;
                break;
            } else if tk.kind == TokKind::Newline && matches!(kind.as_str(), "type" | "enum") {
                sig_end = tk.span.end as usize;
                j += 1;
                break;
            }
            j += 1;
        }
        let mut item_end = sig_end;
        if found_body {
            let mut local: i64 = 1;
            j += 1;
            while j < toks.len() && local > 0 {
                let tk = &toks[j];
                match tk.kind {
                    TokKind::Indent => local += 1,
                    TokKind::Dedent => {
                        local -= 1;
                        if local == 0 {
                            item_end = tk.span.start as usize;
                        }
                    }
                    TokKind::Ident => {
                        refs.insert(tk.ident().unwrap_or("").to_string());
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        if !name.is_empty() {
            let full = String::from_utf8_lossy(&bsrc[item_start..item_end])
                .trim_end_matches('\n')
                .to_string();
            let sig = String::from_utf8_lossy(&bsrc[item_start..sig_end])
                .trim_end_matches('\n')
                .to_string();
            let sym = format!("{}::{}", module, name);
            let item = IndexedItem {
                symbol: sym.clone(),
                module: module.to_string(),
                file: display.to_string(),
                abspath: abspath.to_string(),
                kind: kind.clone(),
                name: name.clone(),
                signature: sig,
                full_source: full.clone(),
                byte_span: (item_start as u32, item_end as u32),
                ast_hash: short_hash(&full),
                deps: refs,
            };
            // Python dict assignment: existing key keeps position.
            if let Some(pos) = self.items.iter().position(|it| it.symbol == sym) {
                self.items[pos] = item;
            } else {
                self.items.push(item);
            }
        }
        j
    }

    // ------------------------------------------------------------ queries
    pub fn resolve_idx(&self, symbol: &str) -> Option<usize> {
        if let Some(pos) = self.items.iter().position(|it| it.symbol == symbol) {
            return Some(pos);
        }
        let cand: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.name == symbol)
            .map(|(i, _)| i)
            .collect();
        if cand.len() == 1 {
            return Some(cand[0]);
        }
        let norm: String = if !symbol.contains("::") {
            symbol.replacen('.', "::", 1)
        } else {
            symbol.to_string()
        };
        for (i, it) in self.items.iter().enumerate() {
            if it.symbol.replace("::", ".") == symbol || it.symbol == norm {
                return Some(i);
            }
        }
        if cand.len() > 1 {
            return Some(cand[0]);
        }
        None
    }

    pub fn resolve(&self, symbol: &str) -> Option<&IndexedItem> {
        self.resolve_idx(symbol).map(|i| &self.items[i])
    }

    pub fn slice(&self, symbol: &str) -> Result<String, StoreError> {
        let target = self
            .resolve(symbol)
            .ok_or_else(|| StoreError(format!("E091: symbol '{}' not found", symbol)))?;
        let mut by_short: HashMap<&str, &IndexedItem> = HashMap::new();
        for it in &self.items {
            by_short.entry(it.name.as_str()).or_insert(it);
        }
        let mut out: Vec<String> =
            vec![format!("# SLICE {} (hash:{})", target.symbol, target.ast_hash)];
        let mut seen: HashSet<String> = HashSet::new();
        for dep in &target.deps {
            let d = match by_short.get(dep.as_str()) {
                Some(d) => *d,
                None => continue,
            };
            if d.symbol == target.symbol || seen.contains(&d.symbol) {
                continue;
            }
            seen.insert(d.symbol.clone());
            if d.kind == "type" || d.kind == "enum" {
                out.push(d.full_source.clone());
                out.push(String::new());
            } else if d.kind == "fn" {
                out.push(format!("# sig {}", d.signature));
            }
        }
        out.push("# target".to_string());
        out.push(target.full_source.clone());
        Ok(out.join("\n") + "\n")
    }

    pub fn patch(
        &mut self,
        symbol: &str,
        new_source: &str,
        expect_hash: Option<&str>,
        write: bool,
    ) -> Result<String, PatchError> {
        lex(new_source).map_err(PatchError::Lex)?;
        let idx = self
            .resolve_idx(symbol)
            .ok_or_else(|| PatchError::Key(format!("E091: symbol '{}' not found", symbol)))?;
        let (target_symbol, target_module, target_file, target_abspath, byte_span, ast_hash) = {
            let t = &self.items[idx];
            (
                t.symbol.clone(),
                t.module.clone(),
                t.file.clone(),
                t.abspath.clone(),
                t.byte_span,
                t.ast_hash.clone(),
            )
        };
        if let Some(h) = expect_hash {
            if !h.is_empty() && ast_hash != h {
                return Err(PatchError::Key(format!(
                    "E090: stale_hash (expected {}, got {})",
                    h, ast_hash
                )));
            }
        }
        let src_b = self
            .files
            .get(&target_abspath)
            .map(|s| s.as_bytes().to_vec())
            .unwrap_or_default();
        let (start, end) = (byte_span.0 as usize, byte_span.1 as usize);
        let mut updated_bytes: Vec<u8> = Vec::new();
        updated_bytes.extend_from_slice(&src_b[..start.min(src_b.len())]);
        updated_bytes.extend_from_slice(new_source.trim_matches('\n').as_bytes());
        updated_bytes.push(b'\n');
        if end <= src_b.len() {
            updated_bytes.extend_from_slice(&src_b[end..]);
        }
        let updated = String::from_utf8_lossy(&updated_bytes).into_owned();
        self.index_file(&target_module, &target_file, &target_abspath, &updated)
            .map_err(PatchError::Lex)?;
        if write {
            std::fs::write(&target_abspath, &updated)
                .map_err(|e| PatchError::Io(format!("{}", e)))?;
        }
        let new_hash = self
            .resolve(&target_symbol)
            .map(|it| it.ast_hash.clone())
            .unwrap_or_default();
        Ok(new_hash)
    }

    pub fn map_lines(
        &self,
        module: Option<&str>,
        query: Option<&str>,
        level: &str,
    ) -> Vec<String> {
        let module_f = module.filter(|s| !s.is_empty());
        let mut by_mod: Vec<(String, Vec<&IndexedItem>)> = Vec::new();
        for it in &self.items {
            match by_mod.iter_mut().find(|(m, _)| *m == it.module) {
                Some((_, rows)) => rows.push(it),
                None => by_mod.push((it.module.clone(), vec![it])),
            }
        }
        let mut mods_sorted: Vec<&(String, Vec<&IndexedItem>)> = by_mod.iter().collect();
        mods_sorted.sort_by(|a, b| a.0.cmp(&b.0));

        if level == "modules" {
            let mut out = Vec::new();
            for (mod_name, items) in mods_sorted {
                if let Some(mf) = module_f {
                    if mod_name != mf {
                        continue;
                    }
                }
                let nf = items.iter().filter(|it| matches!(it.kind.as_str(), "fn" | "test")).count();
                let nt = items
                    .iter()
                    .filter(|it| matches!(it.kind.as_str(), "type" | "enum"))
                    .count();
                out.push(format!("# mod {}: {} fns, {} types", mod_name, nf, nt));
            }
            return out;
        }
        let q = query.filter(|s| !s.is_empty()).map(|s| s.to_lowercase());
        let mut lines: Vec<String> = Vec::new();
        for (mod_name, items) in mods_sorted {
            if let Some(mf) = module_f {
                if mod_name != mf {
                    continue;
                }
            }
            let mut rows_sorted: Vec<&IndexedItem> = items.clone();
            rows_sorted.sort_by(|a, b| a.name.cmp(&b.name));
            let mut rows: Vec<String> = Vec::new();
            for it in rows_sorted {
                if let Some(qs) = &q {
                    if !it.name.to_lowercase().contains(qs.as_str())
                        && !it.signature.to_lowercase().contains(qs.as_str())
                    {
                        continue;
                    }
                }
                rows.push(it.signature.split('\n').next().unwrap_or("").to_string());
            }
            if !rows.is_empty() {
                lines.push(format!("# mod {}", mod_name));
                lines.extend(rows);
            }
        }
        lines
    }

    /// Snapshot/restore for the tools verify-rollback flow (Python
    /// `dict(store.files)` / `dict(store.items)` copies in devmcp).
    pub fn snapshot(&self) -> (HashMap<String, String>, Vec<String>, Vec<IndexedItem>) {
        (self.files.clone(), self.file_order.clone(), self.items.clone())
    }

    pub fn restore(
        &mut self,
        snap: (HashMap<String, String>, Vec<String>, Vec<IndexedItem>),
    ) {
        self.files = snap.0;
        self.file_order = snap.1;
        self.items = snap.2;
    }
}


// ---------------------------------------------------------------- cache
// Transcription of store.py's bundle-cache helpers (§3.6). The
// daemon's run path (Python executor until M4) owns the cache
// files; these mirror the key derivation + JSON envelope.

pub fn cache_dir_for(root: &str) -> String {
    std::path::Path::new(root)
        .join(".rift")
        .join("cache")
        .to_string_lossy()
        .into_owned()
}

pub fn cache_key_for_item(item: &IndexedItem, dep_sigs: &[String]) -> String {
    let mut sigs: Vec<String> = dep_sigs.to_vec();
    sigs.sort();
    crate::hash::content_hash(&format!("{}|{}", item.ast_hash, sigs.join("|")))
}

pub fn cache_get(root: &str, key: &str) -> Option<crate::json::Json> {
    let p = std::path::Path::new(&cache_dir_for(root)).join(format!("{}.json", key));
    let text = std::fs::read_to_string(p).ok()?;
    crate::json::Json::parse(&text).ok()
}

pub fn cache_put(root: &str, key: &str, payload: &crate::json::Json) {
    let dir = cache_dir_for(root);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let p = std::path::Path::new(&dir).join(format!("{}.json", key));
    let tmp = p.with_extension("json.tmp");
    let text = payload.dumps(true);
    if std::fs::write(&tmp, text).is_err() {
        return;
    }
    let _ = std::fs::rename(&tmp, &p);
}
