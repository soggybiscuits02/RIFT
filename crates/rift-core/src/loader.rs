//! Program loading (transcription of the `cli.py` helpers the
//! daemon tools depend on): `discover_files`, `load_program`,
//! `emit_diags`, `apply_safe_fixes`, `_group_diags_by_file`,
//! `_store_for`. Outputs must match Python byte-for-byte,
//! including its exception-string quirks (LoadFailure's
//! tuple-repr message, KeyError repr stripping).

use crate::ast::FileAst;
use crate::diag::Diagnostic;
use crate::fmt::format_source;
use crate::hash::blake2b;
use crate::json::{py_repr_value, py_str_repr, Json};
use crate::parser::{parse_source, SourceError};
use crate::store::ItemStore;
use crate::types::{prepare_program, Checker};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub display: String,
    pub module: String,
    pub abspath: Option<String>,
    pub source: String,
}

fn abspath(p: &Path) -> String {
    let joined: PathBuf = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_default()
            .join(p)
    };
    let mut out: Vec<String> = Vec::new();
    for c in joined.components() {
        match c {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
        }
    }
    format!("/{}", out.join("/"))
}

fn read_utf8(p: &Path) -> Result<String, String> {
    std::fs::read_to_string(p).map_err(|e| format!("{}", e))
}

fn file_stem(p: &Path) -> String {
    match p.file_stem() {
        Some(s) => s.to_string_lossy().into_owned(),
        None => String::new(),
    }
}

/// Python `os.path.splitext(basename)[0]` (leading-dot files keep
/// their full name).
fn stem_of(path_str: &str) -> String {
    let base = path_str.rsplit('/').next().unwrap_or(path_str);
    match base.rfind('.') {
        Some(0) | None => base.to_string(),
        Some(i) => base[..i].to_string(),
    }
}

pub fn discover_files(target: &str) -> Result<Vec<DiscoveredFile>, String> {
    let target = if target.is_empty() { "." } else { target };
    let p = Path::new(target);
    if p.is_file() {
        let src = read_utf8(p)?;
        return Ok(vec![DiscoveredFile {
            module: stem_of(target),
            display: target.to_string(),
            abspath: Some(abspath(p)),
            source: src,
        }]);
    }
    let root = abspath(p);
    let root_pb = PathBuf::from(&root);
    let mut found = Vec::new();
    walk_dir(&root_pb, &root_pb, &mut found)?;
    Ok(found)
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<DiscoveredFile>) -> Result<(), String> {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return Ok(()), // os.walk ignores scandir errors
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if name == ".rift" || name == ".git" || name == "__pycache__" || name.starts_with('.')
            {
                continue;
            }
            // os.walk lists symlinked dirs but does not descend.
            let is_link = entry
                .file_type()
                .map(|t| t.is_symlink())
                .unwrap_or(false);
            if !is_link {
                subdirs.push(path);
            }
        } else if path.is_file() && name.ends_with(".rf") {
            files.push((name, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (_name, ap) in files {
        let src = read_utf8(&ap)?;
        let rel = ap
            .strip_prefix(root)
            .map(|r| r.to_path_buf())
            .unwrap_or_else(|_| ap.clone());
        let rel_display = rel.to_string_lossy().replace('\\', "/");
        let stemless = rel_display.strip_suffix(".rf").unwrap_or(&rel_display);
        let parts: Vec<&str> = stemless.split('/').collect();
        let module = if parts.len() == 1 {
            parts[0].to_string()
        } else {
            parts.join(".")
        };
        out.push(DiscoveredFile {
            display: rel_display,
            module,
            abspath: Some(ap.to_string_lossy().into_owned()),
            source: src,
        });
    }
    for d in subdirs {
        walk_dir(root, &d, out)?;
    }
    Ok(())
}

/// Python `LoadFailure` — `str(e)` is the repr of its
/// `(lines, filemap)` args tuple.
#[derive(Debug)]
pub struct LoadFailure {
    pub rows: Vec<(String, String, i64, i64, String)>, // (file, code, line, col, msg)
    pub filemap: Vec<(String, String)>,                // insertion-ordered
}

impl LoadFailure {
    pub fn py_str(&self) -> String {
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|(f, c, l, col, m)| {
                format!(
                    "({}, {}, {}, {}, {})",
                    py_str_repr(f),
                    py_str_repr(c),
                    l,
                    col,
                    py_str_repr(m)
                )
            })
            .collect();
        let fm: Vec<String> = self
            .filemap
            .iter()
            .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_str_repr(v)))
            .collect();
        format!("([{}], {{{}}})", rows.join(", "), fm.join(", "))
    }
}

#[derive(Debug)]
pub enum LoadError {
    Failure(LoadFailure),
    Other(String),
}

impl LoadError {
    /// Python `str(exception)`.
    pub fn py_str(&self) -> String {
        match self {
            LoadError::Failure(f) => f.py_str(),
            LoadError::Other(s) => s.clone(),
        }
    }
}

pub struct LoadedProgram {
    pub checker: Checker,
    pub files: Vec<DiscoveredFile>,
    pub root: String,
    pub diags: Vec<Diagnostic>,
    pub filemap: Vec<(String, String)>,
}

impl LoadedProgram {
    pub fn file_for_module(&self, module: &str) -> Option<&str> {
        self.filemap
            .iter()
            .find(|(m, _)| m == module)
            .map(|(_, f)| f.as_str())
    }
}

/// Python `devmcp` KeyError rendering: `str(e).strip("'")` where
/// str(KeyError(msg)) is repr(msg). Messages containing single
/// quotes repr with double quotes, so the strip is a no-op and the
/// double quotes survive into the payload.
pub fn keyerror_str(msg: &str) -> String {
    py_str_repr(msg).trim_matches('\'').to_string()
}

fn source_error_row(display: &str, e: &SourceError) -> (String, String, i64, i64, String) {
    let sp = e.span();
    (
        display.to_string(),
        e.code().to_string(),
        sp.line as i64,
        sp.col as i64,
        e.msg().to_string(),
    )
}

pub fn load_program(target: &str) -> Result<LoadedProgram, LoadError> {
    let files = discover_files(target).map_err(LoadError::Other)?;
    if files.is_empty() {
        return Err(LoadError::Failure(LoadFailure {
            rows: vec![(
                "<none>".to_string(),
                "E000".to_string(),
                0,
                0,
                "no .rf files found".to_string(),
            )],
            filemap: Vec::new(),
        }));
    }
    let mut modules: Vec<(String, FileAst)> = Vec::new();
    let mut filemap: Vec<(String, String)> = Vec::new();
    for entry in &files {
        if !filemap.iter().any(|(m, _)| *m == entry.module) {
            filemap.push((entry.module.clone(), entry.display.clone()));
        }
        let fast = parse_source(&entry.source, &entry.module, &entry.display)
            .map_err(|e| {
                LoadError::Failure(LoadFailure {
                    rows: vec![source_error_row(&entry.display.clone(), &e)],
                    filemap: filemap.clone(),
                })
            })?;
        match modules.iter_mut().find(|(m, _)| *m == entry.module) {
            Some((_, existing)) => {
                existing.imports.extend(fast.imports);
                existing.items.extend(fast.items);
            }
            None => modules.push((entry.module.clone(), fast)),
        }
    }
    let mut checker = prepare_program(&mut modules);
    let diags = checker.check_program();
    let root = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(LoadedProgram {
        checker,
        files,
        root,
        diags,
        filemap,
    })
}

pub fn emit_diags(
    diags: &[Diagnostic],
    filemap: &[(String, String)],
    agent: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for d in diags {
        let module = if d.sym.contains("::") {
            d.sym.split("::").next().unwrap_or("")
        } else {
            ""
        };
        let f = filemap
            .iter()
            .find(|(m, _)| m == module)
            .map(|(_, f)| f.as_str())
            .unwrap_or("main.rf");
        if agent {
            out.push(d.to_agent(f));
        } else {
            out.push(d.human(f));
        }
    }
    out
}

const SAFE_FIX_CODES: [&str; 1] = ["E201"];

pub fn safe_fix_insertions(diags: &[Diagnostic]) -> Vec<(i64, usize, String)> {
    let mut out = Vec::new();
    for (idx, d) in diags.iter().enumerate() {
        if SAFE_FIX_CODES.contains(&d.id.as_str()) {
            if let (Some(ins), Some(at)) = (&d.fix_ins, d.fix_at) {
                out.push((at, idx, ins.clone()));
            }
        }
    }
    out
}

pub fn apply_safe_fixes(src: &str, diags: &[Diagnostic]) -> (String, usize) {
    let ins = safe_fix_insertions(diags);
    if ins.is_empty() {
        return (src.to_string(), 0);
    }
    let mut b = src.as_bytes().to_vec();
    let mut sorted = ins.clone();
    sorted.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).reverse());
    for (off, _idx, text) in &sorted {
        if *off >= 0 && (*off as usize) <= b.len() {
            let off = *off as usize;
            let mut nb = Vec::with_capacity(b.len() + text.len());
            nb.extend_from_slice(&b[..off]);
            nb.extend_from_slice(text.as_bytes());
            nb.extend_from_slice(&b[off..]);
            b = nb;
        }
    }
    let new = String::from_utf8_lossy(&b).into_owned();
    let new = match format_source(&new, "main") {
        Ok(f) => f,
        Err(_) => new,
    };
    (new, ins.len())
}

pub fn group_diags_by_file(
    diags: &[Diagnostic],
    filemap: &[(String, String)],
) -> Vec<(String, Vec<Diagnostic>)> {
    let mut out: Vec<(String, Vec<Diagnostic>)> = Vec::new();
    for d in diags {
        let module = if d.sym.contains("::") {
            d.sym.split("::").next().unwrap_or("")
        } else {
            ""
        };
        let disp = filemap
            .iter()
            .find(|(m, _)| m == module)
            .map(|(_, f)| f.clone())
            .unwrap_or_else(|| "main.rf".to_string());
        match out.iter_mut().find(|(k, _)| *k == disp) {
            Some((_, v)) => v.push(d.clone()),
            None => out.push((disp, vec![d.clone()])),
        }
    }
    out
}

pub fn store_for(target: &str) -> Result<ItemStore, String> {
    let mut store = ItemStore::new();
    for entry in discover_files(target)? {
        let ab = entry
            .abspath
            .clone()
            .unwrap_or_else(|| entry.display.clone());
        store
            .index_file(&entry.module, &entry.display, &ab, &entry.source)
            .map_err(|e| e.msg.clone())?;
    }
    Ok(store)
}

/// Content fingerprint: (abspath, blake2b16(source)) per file —
/// the daemon store-cache's second-level key.
pub fn content_fp(target: &str) -> Result<Vec<(Option<String>, [u8; 16])>, String> {
    let mut out = Vec::new();
    for e in discover_files(target)? {
        let digest: [u8; 16] = blake2b(16, e.source.as_bytes()).try_into().unwrap();
        out.push((e.abspath, digest));
    }
    Ok(out)
}

/// Stat fingerprint: (abspath, inode, mtime_ns, size) per file,
/// or None when unavailable (Python returns None likewise).
pub fn stat_fp(target: &str) -> Option<Vec<(String, u64, i128, u64)>> {
    use std::os::unix::fs::MetadataExt;
    let files = discover_files(target).ok()?;
    let mut out = Vec::new();
    for e in &files {
        let ab = e.abspath.as_ref()?;
        let md = std::fs::metadata(ab).ok()?;
        let mtime_ns: i128 = match md.modified() {
            Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(err) => -(err.duration().as_nanos() as i128),
            },
            Err(_) => return None,
        };
        out.push((ab.clone(), md.ino(), mtime_ns, md.len()));
    }
    Some(out)
}

/// Keys of a JSON object (Python `args.get` semantics helper).
pub fn json_truthy(v: Option<&Json>) -> bool {
    match v {
        None | Some(Json::Null) | Some(Json::Bool(false)) => false,
        Some(Json::Int(0)) => false,
        Some(Json::Float(f)) if *f == 0.0 => false,
        Some(Json::Str(s)) => !s.is_empty(),
        Some(Json::Array(a)) => !a.is_empty(),
        Some(Json::Object(o)) => !o.is_empty(),
        _ => true,
    }
}

/// Python `str()` / `repr()` of a JSON value.
pub fn py_str_of(v: &Json) -> String {
    match v {
        Json::Str(s) => s.clone(),
        _ => py_repr_value(v),
    }
}

pub fn filemap_to_map(pairs: &[(String, String)]) -> HashMap<String, String> {
    pairs.iter().cloned().collect()
}

#[allow(dead_code)]
fn _unused(_f: &DiscoveredFile) {
    let _ = file_stem(Path::new(""));
}
