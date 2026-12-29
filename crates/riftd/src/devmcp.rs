//! Dev-mcp tool handlers (transcription of `devmcp.py`'s DevMcp):
//! rift_map / rift_impact / rift_slice / rift_patch / rift_check /
//! rift_mutate / rift_test. Native for map/slice/impact/check/test/
//! mutate (M4b/M4c: rift-interp), patch's Tier-0 step and Tier-2
//! prove (rift-interp::prove over crate::smt). Any handler
//! error falls back to a whole-call proxy when a Python socket is
//! configured (§5.3 fallback rule).

use rift_core::ast::*;
use rift_core::diag::Diagnostic;
use rift_core::json::Json;
use rift_core::loader::{
    apply_safe_fixes, content_fp, emit_diags, group_diags_by_file, json_truthy, keyerror_str,
    load_program, py_str_of, stat_fp, store_for, LoadError,
};
use rift_core::parser::{parse_source, SourceError};
use rift_core::store::{IndexedItem, ItemStore, PatchError};
use rift_core::types::prepare_program;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

// ---------------------------------------------------------------- tools schema
fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn js(s: &str) -> Json {
    Json::Str(s.to_string())
}

pub fn dev_tools() -> Json {
    fn s() -> Json {
        obj(vec![("type", js("string"))])
    }
    fn sdesc(d: &str) -> Json {
        obj(vec![("type", js("string")), ("description", js(d))])
    }
    fn schema(props: Vec<(&str, Json)>, required: &[&str]) -> Json {
        obj(vec![
            ("type", js("object")),
            (
                "properties",
                Json::Object(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            ),
            (
                "required",
                Json::Array(required.iter().map(|r| js(r)).collect()),
            ),
        ])
    }
    fn tool(name: &str, desc: &str, input: Json) -> Json {
        obj(vec![
            ("name", js(name)),
            ("description", js(desc)),
            ("inputSchema", input),
        ])
    }
    Json::Array(vec![
        tool(
            "rift_map",
            "Symbol map of a RIFT project. level='modules' returns one count line per module (O(modules) discovery); module=/query= scope the full listing. Default full listing is ~10x smaller than reading files.",
            schema(
                vec![
                    ("target", sdesc("Project file or directory (default: server cwd)")),
                    (
                        "level",
                        obj(vec![
                            ("type", js("string")),
                            (
                                "enum",
                                Json::Array(vec![js("full"), js("modules")]),
                            ),
                            ("default", js("full")),
                        ]),
                    ),
                    ("module", s()),
                    ("query", s()),
                ],
                &[],
            ),
        ),
        tool(
            "rift_impact",
            "Call-graph impact of a symbol: direct callers, transitive dependents, and affected test/prop/verify symbols. Lets an agent editing one fn know what else must be checked without reading caller files.",
            schema(vec![("symbol", s()), ("target", s())], &["symbol"]),
        ),
        tool(
            "rift_slice",
            "Source text of one symbol (fn/type) by name or qualified name.",
            schema(
                vec![("symbol", sdesc("Symbol name, e.g. 'add' or 'mod::add'")), ("target", s())],
                &["symbol"],
            ),
        ),
        tool(
            "rift_patch",
            "Replace one symbol's source. verify_mode: 'check' (Tier-0 in memory, write only when clean), 'test' (check + write + run tests in the same call), 'prove' (check + write + Tier-2 @verify obligations), 'none' (blind write). On failure with include_slice=true the response carries the symbol's current slice, saving a round-trip.",
            schema(
                vec![
                    ("symbol", s()),
                    ("replacement", sdesc("Full replacement source text for the symbol")),
                    (
                        "verify",
                        obj(vec![
                            ("type", js("boolean")),
                            ("default", Json::Bool(true)),
                            ("description", js("Legacy: true->verify_mode=check")),
                        ]),
                    ),
                    (
                        "verify_mode",
                        obj(vec![
                            ("type", js("string")),
                            (
                                "enum",
                                Json::Array(vec![js("check"), js("test"), js("prove"), js("none")]),
                            ),
                            ("default", js("check")),
                        ]),
                    ),
                    (
                        "include_slice",
                        obj(vec![
                            ("type", js("boolean")),
                            ("default", Json::Bool(false)),
                        ]),
                    ),
                    (
                        "auto_fix",
                        obj(vec![
                            ("type", js("boolean")),
                            ("default", Json::Bool(false)),
                            (
                                "description",
                                js("Apply safe checker fixes (E201 effect tags) to the replacement before verifying; write only if the fixed text checks clean"),
                            ),
                        ]),
                    ),
                    ("expect_hash", sdesc("Optional stale-edit guard (E090 on mismatch)")),
                    (
                        "lock_spec",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    ("target", s()),
                ],
                &["symbol", "replacement"],
            ),
        ),
        tool(
            "rift_check",
            "Parse + Tier-0 check; returns NDJSON-shaped diagnostics. With auto_fix=true, applies safe checker fixes (E201 effect tags) + fmt, writes, and re-checks (applied count + remaining diagnostics in the result). With include_slice=true and symbol set, failures include that symbol's slice.",
            schema(
                vec![
                    ("target", s()),
                    ("symbol", s()),
                    (
                        "auto_fix",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    (
                        "include_slice",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    (
                        "lock_spec",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                ],
                &[],
            ),
        ),
        tool(
            "rift_mutate",
            "Mutation-test one symbol: generates operator/int-literal mutants of its AST, runs the program tests/props (plus the fn's own contracts as oracle) against each, and returns only surviving mutants (boundaries tests miss).",
            schema(
                vec![
                    ("symbol", s()),
                    ("target", s()),
                    (
                        "max_mutants",
                        obj(vec![("type", js("integer")), ("default", Json::Int(20))]),
                    ),
                ],
                &["symbol"],
            ),
        ),
        tool(
            "rift_test",
            "Run test/prop/verify suites; returns summary + failures (with schedules for races).",
            schema(vec![("target", s()), ("filter", s()), ("blame", obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]))], &[]),
        ),
    ])
}

// ---------------------------------------------------------------- errors
enum CallErr {
    Key(String),
    Msg(String),
}
type CResult<T> = Result<T, CallErr>;

impl From<String> for CallErr {
    fn from(s: String) -> Self {
        CallErr::Msg(s)
    }
}

fn err_dict(msg: &str) -> Json {
    obj(vec![("ok", Json::Bool(false)), ("error", js(msg))])
}
fn e091_dict(key_msg: &str) -> Json {
    obj(vec![
        ("ok", Json::Bool(false)),
        ("id", js("E091")),
        ("msg", js(&keyerror_str(key_msg))),
    ])
}
fn e090_dict(key_msg: &str) -> Json {
    obj(vec![
        ("ok", Json::Bool(false)),
        ("id", js("E090")),
        ("msg", js(&keyerror_str(key_msg))),
    ])
}

// ---------------------------------------------------------------- args helpers
fn arg_str<'a>(args: &'a Json, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}
fn arg_string(args: &Json, key: &str, default: &str) -> String {
    arg_str(args, key).unwrap_or(default).to_string()
}
fn arg_truthy(args: &Json, key: &str) -> bool {
    json_truthy(args.get(key))
}
fn arg_filter(args: &Json, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
        Some(v) if json_truthy(Some(v)) => Some("\u{0}__never_matches__".to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------- DevMcp
struct CachedStore {
    built: bool,
    stat_fp: Option<Vec<(String, u64, i128, u64)>>,
    content_fp: Vec<(Option<String>, [u8; 16])>,
    store: ItemStore,
}

pub struct DevMcp {
    default_target: String,
    cache: Mutex<HashMap<String, Arc<RwLock<CachedStore>>>>,
    python_sock: Option<String>,
}

impl DevMcp {
    pub fn new(default_target: &str, python_sock: Option<String>) -> Self {
        DevMcp {
            default_target: if default_target.is_empty() {
                ".".to_string()
            } else {
                default_target.to_string()
            },
            cache: Mutex::new(HashMap::new()),
            python_sock,
        }
    }

    fn target_of(&self, args: &Json) -> String {
        match args.get("target") {
            Some(Json::Str(s)) if !s.is_empty() => s.clone(),
            Some(v) if json_truthy(Some(v)) => py_str_of(v),
            _ => self.default_target.clone(),
        }
    }

    fn store_entry(&self, target: &str) -> Arc<RwLock<CachedStore>> {
        let mut map = self.cache.lock().unwrap();
        map.entry(target.to_string())
            .or_insert_with(|| {
                Arc::new(RwLock::new(CachedStore {
                    built: false,
                    stat_fp: None,
                    content_fp: Vec::new(),
                    store: ItemStore::new(),
                }))
            })
            .clone()
    }

    /// Mirror of Python `_store` cache maintenance: stat fast path,
    /// then BLAKE2b content comparison (identical content refreshes
    /// the stat fingerprint only), else rebuild via `store_for`.
    fn ensure_fresh(&self, entry: &mut CachedStore, key: &str) -> Result<(), String> {
        if entry.built {
            let cur_stat = stat_fp(key);
            if let Some(cs) = &cur_stat {
                if entry.stat_fp.as_ref() == Some(cs) {
                    return Ok(());
                }
            }
            let cur_content = content_fp(key)?;
            if cur_content == entry.content_fp {
                entry.stat_fp = cur_stat;
                return Ok(());
            }
        }
        entry.store = store_for(key)?;
        entry.built = true;
        entry.stat_fp = stat_fp(key);
        entry.content_fp = content_fp(key)?;
        Ok(())
    }

    fn with_store<R>(
        &self,
        target: &str,
        f: impl FnOnce(&mut ItemStore) -> CResult<R>,
    ) -> CResult<R> {
        let key = if target.is_empty() {
            self.default_target.clone()
        } else {
            target.to_string()
        };
        let arc = self.store_entry(&key);
        let mut entry = arc.write().unwrap();
        self.ensure_fresh(&mut entry, &key)
            .map_err(CallErr::Msg)?;
        f(&mut entry.store)
    }

    fn maybe_slice(&self, payload: &mut Json, symbol: &str, target: &str) {
        if symbol.is_empty() {
            return;
        }
        if let Ok(text) = self.with_store(target, |store| {
            store
                .slice(symbol)
                .map_err(|e| CallErr::Key(e.0))
                .map_err(|ce| match ce {
                    CallErr::Key(m) => CallErr::Msg(m),
                    other => other,
                })
        }) {
            if let Json::Object(pairs) = payload {
                pairs.push(("slice".to_string(), Json::Str(text)));
            }
        }
    }

    fn proxy_call(&self, tool: &str, arguments: &Json) -> Result<Json, String> {
        let sock = self
            .python_sock
            .clone()
            .ok_or_else(|| "no python daemon socket configured".to_string())?;
        let mut stream = UnixStream::connect(&sock).map_err(|e| format!("{}", e))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3600)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
        let req = obj(vec![
            ("id", Json::Int(1)),
            ("tool", js(tool)),
            ("arguments", arguments.clone()),
        ]);
        stream
            .write_all(format!("{}\n", req.dumps(true)).as_bytes())
            .map_err(|e| format!("{}", e))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| format!("{}", e))?;
        if n == 0 {
            return Err("python daemon closed connection".to_string());
        }
        let resp = Json::parse(line.trim()).map_err(|e| e)?;
        Ok(resp.get("result").cloned().unwrap_or(Json::Null))
    }

    pub fn call(&self, name: &str, arguments: &Json) -> Result<Json, String> {
        let known = matches!(
            name,
            "rift_map" | "rift_impact" | "rift_slice" | "rift_patch" | "rift_check" | "rift_mutate"
                | "rift_test"
        );
        if !known {
            // §5.3 fallback: unknown tools proxy to Python first.
            if let Ok(v) = self.proxy_call(name, arguments) {
                return Ok(v);
            }
            return Ok(err_dict(&format!("unknown tool '{}'", name)));
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.call_inner(name, arguments)
        }));
        match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(CallErr::Msg(m))) => match self.proxy_call(name, arguments) {
                Ok(v) => Ok(v),
                Err(_) => Err(m),
            },
            Ok(Err(CallErr::Key(_))) => Err("keyerror escaped handler".to_string()),
            Err(_) => match self.proxy_call(name, arguments) {
                Ok(v) => Ok(v),
                Err(pe) => Err(format!("internal panic (no python fallback: {})", pe)),
            },
        }
    }

    fn call_inner(&self, name: &str, args: &Json) -> CResult<Json> {
        match name {
            "rift_map" => self.tool_map(args),
            "rift_impact" => self.tool_impact(args),
            "rift_slice" => self.tool_slice(args),
            "rift_patch" => self.tool_patch(args),
            "rift_check" => self.tool_check(args),
            "rift_mutate" => self.tool_mutate(args),
            "rift_test" => self.tool_test(args),
            _ => Ok(err_dict(&format!("unknown tool '{}'", name))),
        }
    }

    // ------------------------------------------------------------ map
    fn tool_map(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let module = arg_filter(args, "module");
        let query = arg_filter(args, "query");
        let level = arg_str(args, "level").unwrap_or("full");
        self.with_store(&target, |store| {
            Ok(Json::Str(
                store
                    .map_lines(module.as_deref(), query.as_deref(), level)
                    .join("\n"),
            ))
        })
    }

    // ------------------------------------------------------------ slice
    fn tool_slice(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let symbol = arg_string(args, "symbol", "");
        match self.with_store(&target, |store| {
            store.slice(&symbol).map_err(|e| CallErr::Key(e.0))
        }) {
            Ok(text) => Ok(Json::Str(text)),
            Err(CallErr::Key(m)) => Ok(e091_dict(&m)),
            Err(other) => Err(other),
        }
    }

    // ------------------------------------------------------------ impact
    fn tool_impact(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let symbol = arg_string(args, "symbol", "");
        match compute_impact(&target, &symbol) {
            Ok(v) => Ok(v),
            Err(ImpactErr::Key(m)) => Ok(e091_dict(&m)),
            Err(ImpactErr::Msg(m)) => Err(CallErr::Msg(m)),
        }
    }

    // ------------------------------------------------------------ check
    fn tool_check(&self, args: &Json) -> CResult<Json> {
        if arg_truthy(args, "auto_fix") {
            return self.tool_check_auto_fix(args);
        }
        let target = self.target_of(args);
        let include_slice = arg_truthy(args, "include_slice");
        let symbol = arg_string(args, "symbol", "");
        let mut loaded = match load_program(&target) {
            Ok(l) => l,
            Err(LoadError::Failure(f)) => {
                let diags_arr: Vec<Json> = if f.rows.len() >= 5 {
                    f.rows
                        .iter()
                        .map(|(file, code, line, col, msg)| {
                            obj(vec![
                                ("id", js(code)),
                                ("loc", js(&format!("{}:{}:{}", file, line, col))),
                                ("msg", js(msg)),
                            ])
                        })
                        .collect()
                } else {
                    vec![obj(vec![
                        ("id", js("E000")),
                        ("msg", js(&f.py_str())),
                    ])]
                };
                let mut payload = obj(vec![
                    ("ok", Json::Bool(false)),
                    ("diagnostics", Json::Array(diags_arr)),
                ]);
                if include_slice && !symbol.is_empty() {
                    self.maybe_slice(&mut payload, &symbol, &target);
                }
                return Ok(payload);
            }
            Err(LoadError::Other(msg)) => {
                let mut payload = obj(vec![
                    ("ok", Json::Bool(false)),
                    (
                        "diagnostics",
                        Json::Array(vec![obj(vec![
                            ("id", js("E000")),
                            ("msg", js(&msg)),
                        ])]),
                    ),
                ]);
                if include_slice && !symbol.is_empty() {
                    self.maybe_slice(&mut payload, &symbol, &target);
                }
                return Ok(payload);
            }
        };
        if arg_truthy(args, "lock_spec") {
            let extra = rift_core::loader::spec_lock_diags(
                &loaded.checker.prog,
                &rift_core::loader::target_dir(&target),
            );
            loaded.diags.extend(extra);
        }
        let out: Vec<Json> = loaded
            .diags
            .iter()
            .map(|d| {
                let module = d.sym.split("::").next().unwrap_or("");
                Json::Str(
                    d.to_agent(loaded.file_for_module(module).unwrap_or("")),
                )
            })
            .collect();
        let has_diags = !loaded.diags.is_empty();
        let mut payload = obj(vec![
            ("ok", Json::Bool(!has_diags)),
            ("diagnostics", Json::Array(out)),
        ]);
        if has_diags && include_slice && !symbol.is_empty() {
            self.maybe_slice(&mut payload, &symbol, &target);
        }
        Ok(payload)
    }

    fn tool_check_auto_fix(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let include_slice = arg_truthy(args, "include_slice");
        let symbol = arg_string(args, "symbol", "");
        let loaded = match load_program(&target) {
            Ok(l) => l,
            Err(e) => {
                return Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    (
                        "diagnostics",
                        Json::Array(vec![obj(vec![
                            ("id", js("E000")),
                            ("msg", js(&e.py_str())),
                        ])]),
                    ),
                ]));
            }
        };
        let by_file = group_diags_by_file(&loaded.diags, &loaded.filemap);
        let mut applied: i64 = 0;
        let mut changed: Vec<Json> = Vec::new();
        for entry in &loaded.files {
            let abspath = match &entry.abspath {
                Some(a) => a,
                None => continue,
            };
            let diags = by_file
                .iter()
                .find(|(k, _)| *k == entry.display)
                .map(|(_, v)| v.as_slice())
                .unwrap_or(&[]);
            let (new_src, n) = apply_safe_fixes(&entry.source, diags);
            if new_src != entry.source {
                applied += if n > 0 { n as i64 } else { 1 };
                changed.push(js(&entry.display));
                std::fs::write(abspath, &new_src).map_err(|e| CallErr::Msg(format!("{}", e)))?;
            }
        }
        let reloaded = match load_program(&target) {
            Ok(l) => l,
            Err(e) => {
                return Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    ("auto_fixed", Json::Int(applied as i128)),
                    ("files", Json::Array(changed)),
                    (
                        "diagnostics",
                        Json::Array(vec![obj(vec![
                            ("id", js("E000")),
                            ("msg", js(&e.py_str())),
                        ])]),
                    ),
                ]));
            }
        };
        let out: Vec<Json> = reloaded
            .diags
            .iter()
            .map(|d| {
                let module = d.sym.split("::").next().unwrap_or("");
                Json::Str(
                    d.to_agent(reloaded.file_for_module(module).unwrap_or("")),
                )
            })
            .collect();
        let has_diags = !reloaded.diags.is_empty();
        let mut payload = obj(vec![
            ("ok", Json::Bool(!has_diags)),
            ("auto_fixed", Json::Int(applied as i128)),
            ("files", Json::Array(changed)),
            ("diagnostics", Json::Array(out)),
        ]);
        if has_diags && include_slice && !symbol.is_empty() {
            self.maybe_slice(&mut payload, &symbol, &target);
        }
        Ok(payload)
    }

    // ------------------------------------------------------------ patch
    fn tool_patch(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let symbol = arg_string(args, "symbol", "");
        let replacement = arg_string(args, "replacement", "");
        let mode: String = match args.get("verify_mode") {
            Some(Json::Str(s)) if !s.is_empty() => s.clone(),
            Some(v) if json_truthy(Some(v)) => py_str_of(v),
            _ => {
                let legacy = match args.get("verify") {
                    Some(v) => json_truthy(Some(v)),
                    None => true,
                };
                if legacy { "check".to_string() } else { "none".to_string() }
            }
        };
        if !matches!(mode.as_str(), "check" | "test" | "prove" | "none") {
            return Ok(err_dict(&format!("bad verify_mode '{}'", mode)));
        }
        let include_slice = arg_truthy(args, "include_slice");
        let expect_hash: Option<String> = match args.get("expect_hash") {
            Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
            Some(v) if json_truthy(Some(v)) => Some(py_str_of(v)),
            _ => None,
        };
        let verify = mode != "none";
        let lock_spec = arg_truthy(args, "lock_spec");
        let auto_fix = arg_truthy(args, "auto_fix");

        enum Phase {
            Done(Json),
            Applied {
                new_hash: String,
                auto_fixed: usize,
                module: String,
                name: String,
            },
        }

        fn diag_obj(code: &str, msg: &str, file: &str, span: rift_core::span::Span) -> Json {
            obj(vec![
                ("id", js(code)),
                ("msg", js(msg)),
                ("loc", js(&format!("{}:{}:{}", file, span.line, span.col))),
            ])
        }
        fn check_single(
            src: &str,
            module: &str,
            file: &str,
        ) -> Result<Vec<Diagnostic>, SourceError> {
            let f = parse_source(src, module, file)?;
            let mut files = vec![(module.to_string(), f)];
            let mut chk = prepare_program(&mut files);
            Ok(chk.check_program())
        }

        let phase = self.with_store(&target, |store| -> CResult<Phase> {
            let item: IndexedItem = match store.resolve(&symbol) {
                Some(it) => it.clone(),
                None => {
                    return Ok(Phase::Done(e090_dict(&format!(
                        "E091: symbol '{}' not found",
                        symbol
                    ))));
                }
            };
            if lock_spec {
                let dir = rift_core::loader::target_dir(&target);
                if let Ok(cur) = load_program(&target) {
                    let extra = rift_core::loader::spec_lock_diags(&cur.checker.prog, &dir);
                    if let Some(d0) = extra.first() {
                        let f = cur
                            .file_for_module(d0.sym.split("::").next().unwrap_or(""))
                            .unwrap_or("")
                            .to_string();
                        return Ok(Phase::Done(obj(vec![
                            ("ok", Json::Bool(false)),
                            (
                                "diagnostics",
                                Json::Array(vec![diag_obj("E092", &d0.msg, &f, d0.span)]),
                            ),
                        ])));
                    }
                }
                if let Ok(f) = parse_source(&replacement, &item.module, &item.file) {
                    let lock = rift_core::loader::read_spec_lock(&dir);
                    for it in &f.items {
                        if let rift_core::ast::Item::Fn(decl) = it {
                            if decl.name == item.name {
                                let h = rift_core::loader::spec_header_hash(decl);
                                if let Some(old) = lock.get(&item.symbol) {
                                    if *old != h {
                                        return Ok(Phase::Done(obj(vec![
                                            ("ok", Json::Bool(false)),
                                            (
                                                "diagnostics",
                                                Json::Array(vec![diag_obj(
                                                    "E092",
                                                    &format!(
                                                        "spec_locked: replacing '{}' would change its locked spec header",
                                                        item.symbol
                                                    ),
                                                    &item.file,
                                                    decl.span,
                                                )]),
                                            ),
                                        ])));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let snapshot = if verify { Some(store.snapshot()) } else { None };
            let rollback = |store: &mut ItemStore, snap: &Option<_>| {
                if let Some(s) = snap.clone() {
                    store.restore(s);
                }
            };
            match store.patch(&symbol, &replacement, expect_hash.as_deref(), !verify) {
                Err(PatchError::Key(m)) => Ok(Phase::Done(e090_dict(&m))),
                Err(PatchError::Lex(e)) => Ok(Phase::Done(obj(vec![
                    ("ok", Json::Bool(false)),
                    (
                        "diagnostics",
                        Json::Array(vec![diag_obj(&e.code, &e.msg, &item.file, e.span)]),
                    ),
                ]))),
                Err(PatchError::Io(m)) => Err(CallErr::Msg(m)),
                Ok(new_hash) => {
                    if !verify {
                        return Ok(Phase::Applied {
                            new_hash,
                            auto_fixed: 0,
                            module: item.module.clone(),
                            name: item.name.clone(),
                        });
                    }
                    let updated = store
                        .files
                        .get(&item.abspath)
                        .cloned()
                        .unwrap_or_default();
                    let mut updated_src = updated.clone();
                    let mut auto_fixed: usize = 0;
                    let mut vdiags = match check_single(&updated, &item.module, &item.file) {
                        Ok(v) => v,
                        Err(e) => {
                            rollback(store, &snapshot);
                            return Ok(Phase::Done(obj(vec![
                                ("ok", Json::Bool(false)),
                                (
                                    "diagnostics",
                                    Json::Array(vec![diag_obj(
                                        e.code(),
                                        e.msg(),
                                        &item.file,
                                        e.span(),
                                    )]),
                                ),
                            ])));
                        }
                    };
                    if !vdiags.is_empty() && auto_fix {
                        let (fixed_src, nfix) = apply_safe_fixes(&updated, &vdiags);
                        if nfix > 0 {
                            let clean = match check_single(&fixed_src, &item.module, &item.file)
                            {
                                Ok(fd) => fd.is_empty(),
                                Err(_) => false,
                            };
                            if clean {
                                updated_src = fixed_src;
                                auto_fixed = nfix;
                                vdiags = Vec::new();
                            }
                        }
                    }
                    if !vdiags.is_empty() {
                        let lines = emit_diags(
                            &vdiags,
                            &[(item.module.clone(), item.file.clone())],
                            true,
                        );
                        let diags_json: Vec<Json> = lines
                            .iter()
                            .map(|l| Json::parse(l).unwrap_or(Json::Null))
                            .collect();
                        rollback(store, &snapshot);
                        return Ok(Phase::Done(obj(vec![
                            ("ok", Json::Bool(false)),
                            ("patched", js(&symbol)),
                            ("diagnostics", Json::Array(diags_json)),
                        ])));
                    }
                    std::fs::write(&item.abspath, &updated_src)
                        .map_err(|e| CallErr::Msg(format!("{}", e)))?;
                    if auto_fixed > 0 {
                        // Keep the cached store in sync with the
                        // post-fix text (the in-memory splice still
                        // holds the unfixed replacement). fixed_src
                        // already parsed clean, so index_file's lex
                        // cannot fail here.
                        let _ = store.index_file(
                            &item.module,
                            &item.file,
                            &item.abspath,
                            &updated_src,
                        );
                    }
                    Ok(Phase::Applied {
                        new_hash,
                        auto_fixed,
                        module: item.module.clone(),
                        name: item.name.clone(),
                    })
                }
            }
        })?;

        let finish = |payload: Json| -> Json {
            let mut p = payload;
            if include_slice {
                self.maybe_slice(&mut p, &symbol, &target);
            }
            p
        };

        match phase {
            Phase::Done(payload) => Ok(finish(payload)),
            Phase::Applied {
                new_hash,
                auto_fixed,
                module,
                name,
            } => {
                let mut pairs: Vec<(String, Json)> = vec![
                    ("ok".to_string(), Json::Bool(true)),
                    ("patched".to_string(), js(&symbol)),
                    ("hash".to_string(), js(&new_hash)),
                    ("diagnostics".to_string(), Json::Array(vec![])),
                ];
                if auto_fixed > 0 {
                    pairs.push(("auto_fixed".to_string(), Json::Int(auto_fixed as i128)));
                }
                if mode == "test" {
                    let test_args = obj(vec![
                        ("target", js(&target)),
                        (
                            "filter",
                            args.get("filter").cloned().unwrap_or(Json::Null),
                        ),
                    ]);
                    let t = match self.tool_test(&test_args) {
                        Ok(v) => v,
                        Err(CallErr::Msg(m)) => err_dict(&m),
                        Err(CallErr::Key(m)) => err_dict(&m),
                    };
                    pairs.push(("applied".to_string(), Json::Bool(true)));
                    let ok = matches!(t.get("ok"), Some(Json::Bool(true)));
                    pairs.push(("test".to_string(), t));
                    if !ok {
                        if let Some(first) = pairs.first_mut() {
                            first.1 = Json::Bool(false);
                        }
                        return Ok(finish(Json::Object(pairs)));
                    }
                }
                if mode == "prove" {
                    let prove = self.prove_symbol(&module, &name, &target);
                    pairs.push(("applied".to_string(), Json::Bool(true)));
                    let ok = matches!(prove.get("status"), Some(Json::Str(st)) if st == "proved" || st == "skipped");
                    pairs.push(("prove".to_string(), prove));
                    if !ok {
                        if let Some(first) = pairs.first_mut() {
                            first.1 = Json::Bool(false);
                        }
                        return Ok(finish(Json::Object(pairs)));
                    }
                }
                Ok(Json::Object(pairs))
            }
        }
    }

    // ------------------------------------------------------------ prove
    /// Mirror of devmcp._prove_symbol: load the (just-patched) target
    /// fresh, run Tier-2 prove_program, and map the matching entry's
    /// detail to E221/E230/E232 diagnostics.
    fn prove_symbol(&self, module: &str, name: &str, target: &str) -> Json {
        let qname = format!("{}::{}", module, name);
        let loaded = match load_program(target) {
            Ok(l) => l,
            Err(e) => {
                return obj(vec![
                    ("status", js("unknown")),
                    ("error", js(&e.py_str())),
                    ("detail", Json::Array(vec![])),
                ])
            }
        };
        let prog = &loaded.checker.prog;
        for entry in rift_interp::prove::prove_program(prog, true) {
            if entry.symbol == qname {
                let mut detail: Vec<Json> = Vec::new();
                for ob in &entry.detail {
                    if ob.status == "refuted" {
                        let mut pairs: Vec<(String, Json)> = vec![
                            (
                                "id".to_string(),
                                js(if ob.kind == "termination" {
                                    "E221"
                                } else {
                                    "E230"
                                }),
                            ),
                            ("kind".to_string(), js(&ob.kind)),
                            ("line".to_string(), Json::Int(ob.line as i128)),
                            ("msg".to_string(), js(&ob.msg)),
                            (
                                "counterexample".to_string(),
                                ob.counterexample
                                    .clone()
                                    .unwrap_or_else(|| Json::Object(vec![])),
                            ),
                        ];
                        if let Some(ins) = &ob.fix {
                            pairs.push((
                                "fix".to_string(),
                                obj(vec![("ins", js(ins))]),
                            ));
                        }
                        detail.push(Json::Object(pairs));
                    } else if ob.status == "unknown" {
                        detail.push(obj(vec![
                            ("id", js("E232")),
                            ("kind", js(&ob.kind)),
                            ("line", Json::Int(ob.line as i128)),
                            ("msg", js(&ob.msg)),
                        ]));
                    }
                }
                return obj(vec![
                    ("status", js(&entry.status)),
                    ("obligations", Json::Int(entry.obligations as i128)),
                    ("unsupported", Json::Int(entry.unsupported as i128)),
                    ("detail", Json::Array(detail)),
                ]);
            }
        }
        obj(vec![
            ("status", js("skipped")),
            (
                "note",
                js(&format!("{} has no @verify; nothing to prove", qname)),
            ),
        ])
    }

    // ------------------------------------------------------------ mutate/test
    fn tool_mutate(&self, args: &Json) -> CResult<Json> {
        // Mirror of devmcp._mutate: run_mutation(target, symbol,
        // max_mutants or 20); KeyError -> E091 dict (msg is
        // str(KeyError).strip("'") — repr quotes preserved),
        // ValueError -> E000 dict.
        let target = self.target_of(args);
        let symbol: Option<String> = match args.get("symbol") {
            Some(Json::Str(s)) if !s.is_empty() => Some(s.clone()),
            Some(v) if json_truthy(Some(v)) => Some(py_str_of(v)),
            _ => None,
        };
        let max_mutants: i64 = match args.get("max_mutants") {
            Some(v) if json_truthy(Some(v)) => match v {
                Json::Bool(_) => 1,
                Json::Int(i) => (*i).clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                Json::Float(f) => {
                    if f.is_nan() {
                        return Ok(obj(vec![
                            ("ok", Json::Bool(false)),
                            ("id", js("E000")),
                            ("msg", js("cannot convert float NaN to integer")),
                        ]));
                    }
                    if f.is_infinite() {
                        return Ok(obj(vec![
                            ("ok", Json::Bool(false)),
                            ("id", js("E000")),
                            ("msg", js("cannot convert float infinity to integer")),
                        ]));
                    }
                    *f as i64
                }
                Json::Str(s) => match rift_interp::mutate::py_int_parse(s) {
                    Some(v) => v.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                    None => {
                        return Ok(obj(vec![
                            ("ok", Json::Bool(false)),
                            ("id", js("E000")),
                            (
                                "msg",
                                js(&format!(
                                    "invalid literal for int() with base 10: {}",
                                    rift_core::json::py_str_repr(s)
                                )),
                            ),
                        ]))
                    }
                },
                _ => 20,
            },
            _ => 20,
        };
        match rift_interp::mutate::run_mutation(&target, symbol.as_deref(), max_mutants) {
            Ok(report) => Ok(report),
            Err(rift_interp::mutate::MutError::Key(m)) => {
                let msg = rift_core::json::py_str_repr(&m)
                    .trim_matches('\'')
                    .to_string();
                Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    ("id", js("E091")),
                    ("msg", js(&msg)),
                ]))
            }
            Err(rift_interp::mutate::MutError::Value(m)) => Ok(obj(vec![
                ("ok", Json::Bool(false)),
                ("id", js("E000")),
                ("msg", js(&m)),
            ])),
        }
    }

    fn tool_test(&self, args: &Json) -> CResult<Json> {
        // Mirror of devmcp._test: run cmd_test (agent) capturing its
        // stdout lines, then fold them into summary + failures.
        let target = self.target_of(args);
        let filter = arg_filter(args, "filter");
        let (lines, rc) = self.test_lines(&target, filter.as_deref(), matches!(args.get("blame"), Some(Json::Bool(true))))?;
        let mut summary: Option<Json> = None;
        let mut failures: Vec<Json> = Vec::new();
        for ln in &lines {
            if ln.trim().is_empty() {
                continue;
            }
            let v = match Json::parse(ln) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Json::Object(pairs) = &v {
                let has = |k: &str| pairs.iter().any(|(kk, _)| kk == k);
                if has("ok") && has("passed") {
                    summary = Some(v);
                } else if matches!(v.get("pass"), Some(Json::Bool(false))) {
                    failures.push(v);
                }
            }
        }
        let mut summary = match summary {
            Some(s) => s,
            None => obj(vec![
                ("ok", Json::Bool(rc == 0)),
                ("passed", Json::Int(0)),
                ("failed", Json::Int(failures.len() as i128)),
                ("total", Json::Int(failures.len() as i128)),
            ]),
        };
        if let Json::Object(pairs) = &mut summary {
            pairs.retain(|(k, _)| k != "failures");
            pairs.push((
                "failures".to_string(),
                Json::Array(std::mem::take(&mut failures)),
            ));
        }
        Ok(summary)
    }

    /// The `cmd_test` agent lines + return code for a target, with
    /// load/diag failures rendered exactly as `_load_or_report` /
    /// `emit_diags` print them.
    fn test_lines(&self, target: &str, filter: Option<&str>, blame: bool) -> CResult<(Vec<String>, i32)> {
        let mut loaded = match load_program(target) {
            Ok(l) => l,
            Err(LoadError::Failure(f)) => {
                let lines = f
                    .rows
                    .iter()
                    .map(|(file, code, line, col, msg)| {
                        obj(vec![
                            ("id", js(code)),
                            ("loc", js(&format!("{}:{}:{}", file, line, col))),
                            ("msg", js(msg)),
                        ])
                        .dumps(true)
                    })
                    .collect();
                return Ok((lines, 1));
            }
            Err(LoadError::Other(m)) => return Err(CallErr::Msg(m)),
        };
        if !loaded.diags.is_empty() {
            let lines = emit_diags(&loaded.diags, &loaded.filemap, true);
            return Ok((lines, 1));
        }
        let fns = rift_interp::lower_cached(&loaded.checker, &loaded.root);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let outcome = rift_interp::testrun::cmd_test_agent(
            &mut loaded.checker,
            fns,
            None,
            filter,
            200,
            &cwd,
            true,
            blame,
        );
        let rc = if outcome.passed == outcome.total { 0 } else { 1 };
        Ok((outcome.lines, rc))
    }
}

// ---------------------------------------------------------------- impact
enum ImpactErr {
    Key(String),
    Msg(String),
}

fn collect_callees_expr(
    e: &Expr,
    by_short: &HashMap<String, String>,
    params: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    if e.kind == "call" {
        if let Some(a) = &e.a {
            if a.kind == "var" {
                if let Some(n) = a.value.as_str() {
                    if let Some(q) = by_short.get(n) {
                        out.insert(q.clone());
                    }
                }
            }
        }
    } else if e.kind == "var" {
        if let Some(n) = e.value.as_str() {
            if !params.contains(n) {
                if let Some(q) = by_short.get(n) {
                    out.insert(q.clone());
                }
            }
        }
    }
    if let Some(a) = &e.a {
        collect_callees_expr(a, by_short, params, out);
    }
    if let Some(b) = &e.b {
        collect_callees_expr(b, by_short, params, out);
    }
    for it in &e.items {
        match it {
            ExprItem::Expr(x) => collect_callees_expr(x, by_short, params, out),
            ExprItem::Pair(x, y) => {
                collect_callees_expr(x, by_short, params, out);
                collect_callees_expr(y, by_short, params, out);
            }
            ExprItem::Case(c) => match &c.payload {
                CasePayload::Expr(x) => collect_callees_expr(x, by_short, params, out),
                CasePayload::Block(stmts) => {
                    collect_callees_stmts(stmts, by_short, params, out)
                }
            },
        }
    }
    if let Some(b) = &e.body {
        collect_callees_expr(b, by_short, params, out);
    }
}

fn collect_callees_stmts(
    stmts: &[Stmt],
    by_short: &HashMap<String, String>,
    params: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    for s in stmts {
        if let Some(e) = &s.expr {
            collect_callees_expr(e, by_short, params, out);
        }
        if let Some(e) = &s.cond {
            collect_callees_expr(e, by_short, params, out);
        }
        if let Some(t) = &s.target {
            collect_callees_expr(t, by_short, params, out);
        }
        collect_callees_stmts(&s.then, by_short, params, out);
        collect_callees_stmts(&s.els, by_short, params, out);
        for c in &s.cases {
            match &c.payload {
                CasePayload::Expr(x) => collect_callees_expr(x, by_short, params, out),
                CasePayload::Block(b) => collect_callees_stmts(b, by_short, params, out),
            }
        }
    }
}

fn compute_impact(target: &str, symbol: &str) -> Result<Json, ImpactErr> {
    let loaded = load_program(target).map_err(|e| ImpactErr::Msg(e.py_str()))?;
    let prog = &loaded.checker.prog;
    let mut decls: Vec<(String, FnDef)> = Vec::new();
    for (mod_name, f) in &prog.modules {
        for it in &f.items {
            if let Item::Fn(fd) = it {
                let q = format!("{}::{}", mod_name, fd.name);
                match decls.iter_mut().find(|(n, _)| *n == q) {
                    Some(e) => e.1 = fd.clone(),
                    None => decls.push((q, fd.clone())),
                }
            }
        }
    }
    let mut qname: Option<String> = None;
    if decls.iter().any(|(n, _)| n == symbol) {
        qname = Some(symbol.to_string());
    } else if !symbol.contains("::") {
        let mut matches: Vec<String> = decls
            .iter()
            .filter(|(_, d)| d.name == symbol)
            .map(|(n, _)| n.clone())
            .collect();
        matches.sort();
        qname = matches.into_iter().next();
    }
    let qname = match qname {
        Some(q) => q,
        None => {
            return Err(ImpactErr::Key(format!(
                "E091: symbol '{}' not found",
                symbol
            )))
        }
    };
    let mut by_short: HashMap<String, String> = HashMap::new();
    for (q, d) in &decls {
        by_short.entry(d.name.clone()).or_insert_with(|| q.clone());
    }
    let mut reverse: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (caller_q, decl) in &decls {
        let param_names: HashSet<String> = decl.params.iter().map(|p| p.name.clone()).collect();
        let mut callees: HashSet<String> = HashSet::new();
        collect_callees_stmts(&decl.body, &by_short, &param_names, &mut callees);
        for c in callees {
            reverse.entry(c).or_default().insert(caller_q.clone());
        }
    }
    let direct: BTreeSet<String> = reverse
        .get(&qname)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|q| *q != qname)
        .collect();
    let mut seen: BTreeSet<String> = direct.clone();
    let mut frontier: Vec<String> = direct.iter().cloned().collect();
    while !frontier.is_empty() {
        let mut nxt: Vec<String> = Vec::new();
        for cur in &frontier {
            if let Some(callers) = reverse.get(cur) {
                for caller in callers {
                    if !seen.contains(caller) && caller != &qname {
                        seen.insert(caller.clone());
                        nxt.push(caller.clone());
                    }
                }
            }
        }
        frontier = nxt;
    }
    let affected: Vec<String> = seen
        .iter()
        .filter(|q| {
            decls
                .iter()
                .find(|(n, _)| n == *q)
                .map(|(_, d)| matches!(d.kind.as_str(), "test" | "prop" | "verify"))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    let transitive: Vec<String> = seen.difference(&direct).cloned().collect();
    Ok(obj(vec![
        ("symbol", js(&qname)),
        (
            "direct",
            Json::Array(direct.into_iter().map(Json::Str).collect()),
        ),
        (
            "transitive",
            Json::Array(transitive.into_iter().map(Json::Str).collect()),
        ),
        (
            "affected_tests",
            Json::Array(affected.into_iter().map(Json::Str).collect()),
        ),
    ]))
}
