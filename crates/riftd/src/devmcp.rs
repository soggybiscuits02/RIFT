//! Dev-mcp tool handlers (transcription of `devmcp.py`'s DevMcp):
//! rift_map / rift_impact / rift_slice / rift_patch / rift_check /
//! rift_mutate / rift_test / rift_repair. Native for map/slice/impact/check/test/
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
#[cfg(unix)]
use std::os::unix::net::UnixStream;
/// Non-unix: the python-daemon proxy socket is AF_UNIX-only and
/// unreachable here (proxy_call errors out); dev-mcp over stdio is
/// unaffected. Alias keeps proxy_call compiling.
#[cfg(not(unix))]
type UnixStream = std::net::TcpStream;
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
            "rift_tx",
            "Atomic multi-symbol transaction: apply every {symbol, replacement, expect_hash?} patch in memory, verify the WHOLE program (Tier-0 check of all modules together, so signature changes + caller updates land or fail as one), then write all touched files only when verification passes. verify_mode: 'check' (default), 'test' (check + run test/prop/verify suites in memory before writing), 'prove' (check + Tier-2 obligations of patched symbols), 'none' (blind write). lock_spec=true refuses patches that change locked req/ens/@total/@verify/@equiv headers (E092). On any failure nothing is written and the store rolls back: {ok:false, rolled_back:true, diagnostics:[...]}.",
            schema(
                vec![
                    (
                        "patches",
                        obj(vec![
                            ("type", js("array")),
                            (
                                "items",
                                obj(vec![
                                    ("type", js("object")),
                                    (
                                        "properties",
                                        Json::Object(vec![
                                            ("symbol".to_string(), s()),
                                            (
                                                "replacement".to_string(),
                                                sdesc("Full replacement source text for the symbol"),
                                            ),
                                            ("expect_hash".to_string(), s()),
                                        ]),
                                    ),
                                    (
                                        "required",
                                        Json::Array(vec![js("symbol"), js("replacement")]),
                                    ),
                                ]),
                            ),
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
                        "lock_spec",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    ("filter", s()),
                    ("target", s()),
                ],
                &["patches"],
            ),
        ),
        tool(
            "rift_equiv",
            "Differential equivalence of two fns: Tier-1 fuzz (identical inputs to fresh identical machines; greedy-shrunk counterexample on divergence) plus optional Tier-2 Z3 prove (prove=true runs it first; a refuted counterexample must reproduce under the interpreter). Returns {ok, old, new, status: proved|equivalent|divergent|refuted|error, tier2, iterations, skipped, counterexample, old_outcome, new_outcome}.",
            schema(
                vec![
                    ("old", s()),
                    ("new", s()),
                    (
                        "prove",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    (
                        "iterations",
                        obj(vec![("type", js("integer")), ("default", Json::Int(200))]),
                    ),
                    (
                        "seed",
                        obj(vec![("type", js("integer")), ("default", Json::Int(0))]),
                    ),
                    ("target", s()),
                ],
                &["old", "new"],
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
        tool(
            "rift_refactor",
            "Verified whole-program refactors. op='rename' (default): rename a fn/type/enum symbol — rewrites the declaration, same-module references, qualified `mod::name` references, and bare references in modules without their own same-named symbol. op='add_param': add a parameter ('param'='name: Type', 'default'=expr spliced at every call site, 'position'='end'|'start') to a fn and all its call sites in one transaction. op='change_ret': rewrite a fn's declared return type ('new_ret'=type text); body rets are yours to fix and verification reports mismatches. All ops verify the WHOLE program before writing (verify_mode 'check' default, 'test' also runs suites in memory, 'prove' also checks Tier-2 obligations, 'none' blind-writes); any failure rolls back and writes nothing. dry_run=true plans + verifies without writing. Returns {ok, renamed|param_added|ret_changed, to, op, files, edits, diagnostics, rolled_back}.",
            schema(
                vec![
                    ("symbol", sdesc("Symbol to refactor, e.g. 'add' or 'mod::add'")),
                    ("new_name", sdesc("New short name for op='rename' (must be a valid identifier)")),
                    (
                        "op",
                        obj(vec![
                            ("type", js("string")),
                            (
                                "enum",
                                Json::Array(vec![js("rename"), js("add_param"), js("change_ret")]),
                            ),
                            ("default", js("rename")),
                            ("description", js("rename (default) | add_param | change_ret")),
                        ]),
                    ),
                    ("param", sdesc("For op='add_param': 'name: Type' declaration text")),
                    ("default", sdesc("For op='add_param': default expression spliced at every call site")),
                    (
                        "position",
                        obj(vec![
                            ("type", js("string")),
                            ("enum", Json::Array(vec![js("end"), js("start")])),
                            ("default", js("end")),
                            ("description", js("For op='add_param': where to insert the new parameter")),
                        ]),
                    ),
                    ("new_ret", sdesc("For op='change_ret': new return type text, e.g. 'u64?' or 'Result[u64, str]'")),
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
                        "dry_run",
                        obj(vec![
                            ("type", js("boolean")),
                            ("default", Json::Bool(false)),
                            ("description", js("Plan + verify only; write nothing")),
                        ]),
                    ),
                    (
                        "lock_spec",
                        obj(vec![("type", js("boolean")), ("default", Json::Bool(false))]),
                    ),
                    ("filter", s()),
                    ("target", s()),
                ],
                &["symbol", "new_name"],
            ),
        ),
        tool(
            "rift_repair",
            "One-call repair capsule for a failing symbol: its slice, req/ens contracts, the failure record (named test/prop/verify run now — trap id/msg, variable bindings, shrunk counterexample — or a caller-supplied diagnostic object), direct callers with call-site lines, callee signatures, and affected tests, greedily packed into budget_chars (default 6000) so an agent can fix from one call instead of searching the repo after an error. Returns {ok, symbol, failure, contracts, slice, callers, callees, affected_tests, budget_chars, used_chars, truncated, omitted}.",
            schema(
                vec![
                    ("symbol", sdesc("Failing symbol, e.g. 'add' or 'mod::add'")),
                    ("test", sdesc("Test/prop/verify name or filter to run now for the failure record")),
                    ("diagnostic", obj(vec![("type", js("object")), ("description", js("Diagnostic object from rift_check/test output, echoed into the capsule"),)])),
                    ("budget_chars", obj(vec![("type", js("integer")), ("default", Json::Int(6000))])),
                    ("include_callers", obj(vec![("type", js("boolean")), ("default", Json::Bool(true))])),
                    ("include_callees", obj(vec![("type", js("boolean")), ("default", Json::Bool(true))])),
                    ("target", s()),
                ],
                &["symbol"],
            ),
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
        #[cfg(not(unix))]
        {
            let _ = (tool, arguments);
            Err("python daemon proxy needs an AF_UNIX socket (unavailable on this platform)"
                .to_string())
        }
        #[cfg(unix)]
        {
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
    }

    pub fn call(&self, name: &str, arguments: &Json) -> Result<Json, String> {
        let known = matches!(
            name,
            "rift_map" | "rift_impact" | "rift_slice" | "rift_patch" | "rift_check" | "rift_mutate"
                | "rift_test" | "rift_tx" | "rift_equiv" | "rift_refactor" | "rift_repair"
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
            "rift_tx" => self.tool_tx(args),
            "rift_equiv" => self.tool_equiv(args),
            "rift_refactor" => self.tool_refactor(args),
            "rift_repair" => self.tool_repair(args),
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

    // ------------------------------------------------------------ repair
    /// One-call repair capsule (bet 5): failing fn slice + contracts,
    /// failure record (named test/prop run now: trap id/msg, bindings,
    /// shrunk counterexample — or a caller-supplied diagnostic),
    /// direct callers with call sites, callee signatures, affected
    /// tests — greedily packed into a character budget.
    fn tool_repair(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let symbol = arg_string(args, "symbol", "");
        if symbol.is_empty() {
            return Ok(err_dict("E092: rift_repair requires 'symbol'"));
        }
        let budget: usize = match args.get("budget_chars").and_then(|v| v.as_int()) {
            Some(n) if n > 0 => n as usize,
            _ => 6000,
        };
        let slice = match self.with_store(&target, |store| {
            store.slice(&symbol).map_err(|e| CallErr::Key(e.0))
        }) {
            Ok(t) => t,
            Err(CallErr::Key(m)) => return Ok(e091_dict(&m)),
            Err(other) => return Err(other),
        };
        let short = symbol.rsplit("::").next().unwrap_or(&symbol).to_string();
        let contracts: Vec<String> = slice
            .lines()
            .filter(|ln| {
                let t = ln.trim_start();
                t.starts_with("req ") || t.starts_with("ens ")
            })
            .map(|ln| ln.trim().to_string())
            .collect();
        let mut failure: Json = Json::Null;
        if let Some(test_name) = arg_filter(args, "test") {
            failure = self.repair_failure(&target, &test_name)?;
        } else if let Some(d) = args.get("diagnostic") {
            failure = d.clone();
        }
        let mut used: usize = slice.len()
            + failure.dumps(true).len()
            + contracts.iter().map(|c| c.len()).sum::<usize>();
        let mut omitted: Vec<String> = Vec::new();
        let mut callers: Vec<Json> = Vec::new();
        let mut callees: Vec<Json> = Vec::new();
        let mut affected_tests: Vec<String> = Vec::new();
        let mut qname = symbol.clone();
        if !matches!(args.get("include_callers"), Some(Json::Bool(false))) {
            if let Ok(imp) = compute_impact(&target, &symbol) {
                if let Some(Json::Str(q)) = imp.get("symbol") {
                    qname = q.clone();
                }
                if let Some(Json::Array(ts)) = imp.get("affected_tests") {
                    affected_tests = ts
                        .iter()
                        .filter_map(|v| v.as_str().map(|x| x.to_string()))
                        .collect();
                }
                let direct: Vec<String> = match imp.get("direct") {
                    Some(Json::Array(a)) => a
                        .iter()
                        .filter_map(|v| v.as_str().map(|x| x.to_string()))
                        .collect(),
                    _ => Vec::new(),
                };
                let needle = format!("{}(", short);
                for caller in &direct {
                    let cslice = match self.with_store(&target, |store| {
                        store.slice(caller).map_err(|e| CallErr::Key(e.0))
                    }) {
                        Ok(t) => t,
                        Err(_) => continue,
                    };
                    let signature = slice_signature(&cslice);
                    let call_lines: Vec<String> = cslice
                        .lines()
                        .filter(|ln| {
                            !ln.trim_start().starts_with('#') && ln.contains(&needle)
                        })
                        .map(|ln| ln.trim().to_string())
                        .collect();
                    let entry = obj(vec![
                        ("symbol", js(caller)),
                        ("signature", js(&signature)),
                        (
                            "call_lines",
                            Json::Array(call_lines.iter().map(|x| js(x)).collect()),
                        ),
                    ]);
                    let cost = entry.dumps(true).len();
                    if used + cost <= budget {
                        used += cost;
                        callers.push(entry);
                    } else {
                        omitted.push(format!("caller {}", caller));
                    }
                }
            }
        }
        if !matches!(args.get("include_callees"), Some(Json::Bool(false))) {
            for callee in self.repair_callees(&target, &qname) {
                let sig = match self.with_store(&target, |store| {
                    store.slice(&callee).map_err(|e| CallErr::Key(e.0))
                }) {
                    Ok(t) => slice_signature(&t),
                    Err(_) => continue,
                };
                let entry = obj(vec![("symbol", js(&callee)), ("signature", js(&sig))]);
                let cost = entry.dumps(true).len();
                if used + cost <= budget {
                    used += cost;
                    callees.push(entry);
                } else {
                    omitted.push(format!("callee {}", callee));
                }
            }
        }
        Ok(obj(vec![
            ("ok", Json::Bool(true)),
            ("symbol", js(&qname)),
            ("failure", failure),
            (
                "contracts",
                Json::Array(contracts.iter().map(|x| js(x)).collect()),
            ),
            ("slice", js(&slice)),
            ("callers", Json::Array(callers)),
            ("callees", Json::Array(callees)),
            (
                "affected_tests",
                Json::Array(affected_tests.iter().map(|x| js(x)).collect()),
            ),
            ("budget_chars", Json::Int(budget as i128)),
            ("used_chars", Json::Int(used as i128)),
            ("truncated", Json::Bool(!omitted.is_empty())),
            (
                "omitted",
                Json::Array(omitted.iter().map(|x| js(x)).collect()),
            ),
        ]))
    }

    /// Failure record for a named test/prop/verify: run it via the
    /// same agent-lines path as rift_test and return the first
    /// failure entry (trap id/msg + bindings, or prop
    /// counterexample), or an ok marker when it passes.
    fn repair_failure(&self, target: &str, filter: &str) -> CResult<Json> {
        let (lines, _rc) = self.test_lines(target, Some(filter), false)?;
        for ln in &lines {
            if let Ok(Json::Object(pairs)) = Json::parse(ln) {
                let get = |k: &str| {
                    pairs
                        .iter()
                        .find(|(kk, _)| kk == k)
                        .map(|(_, v)| v.clone())
                };
                if matches!(get("pass"), Some(Json::Bool(false))) {
                    return Ok(Json::Object(pairs));
                }
                if matches!(get("ok"), Some(Json::Bool(true))) {
                    return Ok(obj(vec![
                        ("ok", Json::Bool(true)),
                        ("msg", js("test passed")),
                    ]));
                }
            }
        }
        Ok(obj(vec![("msg", js("no matching test result"))]))
    }

    /// Direct callees (qualified names, sorted) of a symbol.
    fn repair_callees(&self, target: &str, qname: &str) -> Vec<String> {
        let loaded = match load_program(target) {
            Ok(l) => l,
            _ => return Vec::new(),
        };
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
        let mut by_short: HashMap<String, String> = HashMap::new();
        for (q, d) in &decls {
            by_short.entry(d.name.clone()).or_insert_with(|| q.clone());
        }
        let mut out: Vec<String> = Vec::new();
        if let Some((_, decl)) = decls.iter().find(|(n, _)| n == qname) {
            let param_names: HashSet<String> =
                decl.params.iter().map(|p| p.name.clone()).collect();
            let mut callees: HashSet<String> = HashSet::new();
            collect_callees_stmts(&decl.body, &by_short, &param_names, &mut callees);
            out = callees.into_iter().collect();
            out.sort();
        }
        out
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
                let diags_arr: Vec<Json> = if !f.rows.is_empty() {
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
        // v0.4 #1: additive files/cache fields so the native `rift`
        // CLI's auto-daemon check path can render the exact
        // `rift check --agent` ok payload ({files, cache:{hits,
        // misses}, ms}) without re-loading client-side.
        let mut cache_hits: i128 = 0;
        let mut cache_total: i128 = 0;
        {
            let mut mods: Vec<&(String, rift_core::ast::FileAst)> =
                loaded.checker.prog.modules.iter().collect();
            mods.sort_by(|a, b| a.0.cmp(&b.0));
            for (mod_name, file) in mods {
                {
                    for item in &file.items {
                        if let rift_core::ast::Item::Fn(decl) = item {
                            let k = format!(
                                "{}::{}={}",
                                mod_name,
                                decl.name,
                                rift_core::hash::content_hash(
                                    &rift_core::fmt::format_item(item)
                                )
                            );
                            cache_total += 1;
                            let kk = rift_core::hash::content_hash(&format!(
                                "{}|{}",
                                rift_interp::CACHE_VERSION,
                                k
                            ));
                            if std::path::Path::new(&rift_core::store::cache_dir_for(
                                &loaded.root,
                            ))
                            .join(format!("item_{}.json", kk))
                            .exists()
                            {
                                cache_hits += 1;
                            }
                        }
                    }
                }
            }
        }
        let mut payload = obj(vec![
            ("ok", Json::Bool(!has_diags)),
            ("diagnostics", Json::Array(out)),
            ("files", Json::Int(loaded.files.len() as i128)),
            (
                "cache",
                obj(vec![
                    ("hits", Json::Int(cache_hits)),
                    ("misses", Json::Int(cache_total - cache_hits)),
                ]),
            ),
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
        // (module, display, abspath, new text) for store refresh:
        // files are written to DISK here, but the daemon's in-memory
        // ItemStore would keep serving the pre-fix text (unfixed
        // signatures) until re-indexed.
        let mut refresh: Vec<(String, String, String, String)> = Vec::new();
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
                refresh.push((
                    entry.module.clone(),
                    entry.display.clone(),
                    abspath.clone(),
                    new_src,
                ));
            }
        }
        if !refresh.is_empty() {
            let _ = self.with_store(&target, |store| {
                for (module, display, abspath, new_src) in &refresh {
                    let _ = store.index_file(module, display, abspath, new_src);
                }
                Ok(())
            });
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
            let f = rift_core::dialect::parse_source_dialect(src, module, file)?;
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
                if let Ok(f) = rift_core::dialect::parse_source_dialect(
                    &replacement,
                    &item.module,
                    &item.file,
                ) {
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
                    // Keep the cached store byte-identical to what
                    // was written, unconditionally: the in-memory
                    // splice holds the pre-auto-fix text, so serving
                    // from the store without re-indexing would hand
                    // later calls an unfixed signature. Skipped when
                    // the bytes already match (preserves item order);
                    // index_file's lex cannot fail — the written
                    // text just parsed clean.
                    if store.files.get(&item.abspath) != Some(&updated_src) {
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

    // ------------------------------------------------------------ equiv
    fn tool_equiv(&self, args: &Json) -> CResult<Json> {
        let target = self.target_of(args);
        let loaded = match load_program(&target) {
            Ok(l) => l,
            Err(LoadError::Failure(f)) => {
                return Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    ("status", js("error")),
                    ("error", js(&f.py_str())),
                ]));
            }
            Err(LoadError::Other(m)) => {
                return Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    ("status", js("error")),
                    ("error", js(&m)),
                ]));
            }
        };
        if !loaded.diags.is_empty() {
            let lines = emit_diags(&loaded.diags, &loaded.filemap, true);
            let dobjs: Vec<Json> = lines
                .iter()
                .map(|l| Json::parse(l).unwrap_or(Json::Null))
                .collect();
            return Ok(obj(vec![
                ("ok", Json::Bool(false)),
                ("status", js("error")),
                ("diagnostics", Json::Array(dobjs)),
            ]));
        }
        let prog = &loaded.checker.prog;
        let old_s = arg_string(args, "old", "");
        let new_s = arg_string(args, "new", "");
        let old_q = rift_interp::equiv::resolve_qname(prog, &old_s, None);
        let new_q = rift_interp::equiv::resolve_qname(prog, &new_s, None);
        let (old_q, new_q) = match (old_q, new_q) {
            (Some(o), Some(n)) => (o, n),
            (o, n) => {
                let bad = if o.is_none() { &old_s } else { &new_s };
                return Ok(obj(vec![
                    ("ok", Json::Bool(false)),
                    ("status", js("error")),
                    (
                        "error",
                        js(&format!("equiv target '{}' not found", bad)),
                    ),
                ]));
            }
        };
        let fns = rift_interp::lower_cached(&loaded.checker, &loaded.root);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let make_machine = |seed: i64| -> rift_interp::machine::Machine<'_> {
            let mut ctx = rift_interp::runtime::Ctx::new();
            ctx.fuel = Some(10_000_000);
            ctx.seed = seed as i128;
            ctx.deterministic = true;
            ctx.fs_root = Some(cwd.clone());
            ctx.net_allowed = false;
            rift_interp::machine::Machine::new(Some(prog), fns.clone(), ctx, true)
        };
        let iterations = match args.get("iterations") {
            Some(Json::Int(i)) if *i != 0 => *i,
            _ => 200,
        };
        let seed = match args.get("seed") {
            Some(Json::Int(i)) => *i as i64,
            _ => 0,
        };
        let payload = rift_interp::equiv::run_equiv(
            &make_machine,
            prog,
            &old_q,
            &new_q,
            arg_truthy(args, "prove"),
            iterations,
            seed,
        );
        let ok = payload.status == "proved" || payload.status == "equivalent";
        let mut pairs: Vec<(String, Json)> = vec![("ok".to_string(), Json::Bool(ok))];
        pairs.extend(payload.pairs());
        Ok(Json::Object(pairs))
    }

    // ------------------------------------------------------------ tx
    fn tx_prepare(
        texts: &[(String, String, String, String)],
    ) -> (Vec<(String, FileAst)>, Vec<(String, String)>, Option<Json>) {
        // Whole-program build from in-memory store texts, mirroring
        // loader merge (imports/items extended per file in store
        // order). Returns (files, filemap, error_dict|None).
        let mut files: Vec<(String, FileAst)> = Vec::new();
        let mut filemap: Vec<(String, String)> = Vec::new();
        for (_ap, module, display, text) in texts {
            if !filemap.iter().any(|(m, _)| m == module) {
                filemap.push((module.clone(), display.clone()));
            }
            match rift_core::dialect::parse_source_dialect(text, module, display) {
                Ok(fast) => {
                    if let Some(existing) = files.iter_mut().find(|(m, _)| m == module) {
                        existing.1.imports.extend(fast.imports);
                        existing.1.items.extend(fast.items);
                    } else {
                        files.push((module.clone(), fast));
                    }
                }
                Err(e) => {
                    return (
                        files,
                        filemap,
                        Some(obj(vec![
                            ("id", js(e.code())),
                            ("msg", js(e.msg())),
                            (
                                "loc",
                                js(&format!(
                                    "{}:{}:{}",
                                    display,
                                    e.span().line,
                                    e.span().col
                                )),
                            ),
                        ])),
                    );
                }
            }
        }
        (files, filemap, None)
    }

    fn tx_run_tests(
        &self,
        checker: &mut rift_core::types::Checker,
        filter: Option<&str>,
        root: &str,
    ) -> Json {
        // In-memory test/prop/verify run over a prepared program
        // (mirrors Python devmcp._tx_run_tests).
        struct TxCase {
            qname: String,
            label: String,
            kind: String,
            decl: FnDef,
            param_tys: Vec<rift_core::types::Ty>,
        }
        let mut cases: Vec<TxCase> = Vec::new();
        {
            let mut mods: Vec<&(String, FileAst)> = checker.prog.modules.iter().collect();
            mods.sort_by(|a, b| a.0.cmp(&b.0));
            for (mod_name, file) in mods {
                for item in &file.items {
                    let decl = match item {
                        Item::Fn(d) => d,
                        _ => continue,
                    };
                    if !["test", "prop", "verify"].contains(&decl.kind.as_str()) {
                        continue;
                    }
                    cases.push(TxCase {
                        qname: format!("{}::{}", mod_name, decl.name),
                        label: if decl.title.is_empty() {
                            decl.name.clone()
                        } else {
                            decl.title.clone()
                        },
                        kind: decl.kind.clone(),
                        decl: decl.clone(),
                        param_tys: Vec::new(),
                    });
                }
            }
        }
        for case in cases.iter_mut() {
            let mut tys = Vec::new();
            for p in &case.decl.params {
                match &p.ty {
                    Some(tr) => tys.push(checker.tyref_to_ty(Some(tr), None)),
                    None => tys.push(rift_core::types::Ty::Any),
                }
            }
            case.param_tys = tys;
        }
        let prog = &checker.prog;
        let fns = rift_interp::lower_cached(checker, root);
        let make_machine = |seed: i64| -> rift_interp::machine::Machine<'_> {
            let mut ctx = rift_interp::runtime::Ctx::new();
            ctx.fuel = Some(10_000_000);
            ctx.seed = seed as i128;
            ctx.deterministic = true;
            ctx.fs_root = Some(
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            ctx.net_allowed = false;
            rift_interp::machine::Machine::new(Some(prog), fns.clone(), ctx, true)
        };
        let mut passed: i128 = 0;
        let mut failed: i128 = 0;
        let mut failures: Vec<Json> = Vec::new();
        for case in &cases {
            if let Some(f) = filter {
                if !case.label.contains(f) && !case.qname.contains(f) {
                    continue;
                }
            }
            let qname = &case.qname;
            let mut failure: Option<String> = None;
            match case.kind.as_str() {
                "test" => {
                    let mut machine = make_machine(0);
                    if let Err(t) = machine.call(qname, Vec::new()) {
                        failure = Some(format!("{}: {}", t.code, t.msg));
                        let bindings = t
                            .detail
                            .iter()
                            .find(|(k, _)| k == "bindings")
                            .map(|(_, v)| v.clone())
                            .unwrap_or_else(|| Json::Object(vec![]));
                        failures.push(obj(vec![
                            ("test", js(qname)),
                            ("kind", js("test")),
                            ("pass", Json::Bool(false)),
                            ("id", js(&t.code)),
                            ("msg", js(&t.msg)),
                            ("bindings", bindings),
                        ]));
                    }
                }
                "prop" => {
                    let res = rift_interp::fuzz::run_prop(
                        &make_machine,
                        prog,
                        qname,
                        200,
                        0,
                        &case.decl,
                        &case.param_tys,
                    );
                    if !res.ok {
                        let msg = res
                            .error
                            .clone()
                            .unwrap_or_else(|| "prop failed".to_string());
                        failure = Some(msg.clone());
                        failures.push(obj(vec![
                            ("test", js(qname)),
                            ("kind", js("prop")),
                            ("pass", Json::Bool(false)),
                            ("msg", js(&msg)),
                            (
                                "counterexample",
                                Json::Array(
                                    res.counterexample.iter().map(|x| js(x)).collect(),
                                ),
                            ),
                        ]));
                    }
                }
                "verify" => {
                    let res = rift_interp::fuzz::run_verify(&make_machine, qname);
                    if !res.ok {
                        let msg = res
                            .error
                            .clone()
                            .unwrap_or_else(|| "verify failed".to_string());
                        failure = Some(msg.clone());
                        failures.push(obj(vec![
                            ("test", js(qname)),
                            ("kind", js("verify")),
                            ("pass", Json::Bool(false)),
                            ("msg", js(&msg)),
                            ("seed", res.seed.map(Json::Int).unwrap_or(Json::Null)),
                        ]));
                    }
                }
                _ => {}
            }
            if failure.is_none() {
                passed += 1;
            } else {
                failed += 1;
            }
        }
        obj(vec![
            ("ok", Json::Bool(failed == 0)),
            ("passed", Json::Int(passed)),
            ("failed", Json::Int(failed)),
            ("total", Json::Int(passed + failed)),
            ("failures", Json::Array(failures)),
        ])
    }

    fn tool_tx(&self, args: &Json) -> CResult<Json> {
        // Atomic multi-symbol transaction: apply all patches in
        // memory, verify the whole program, write only on success;
        // any failure rolls the store back and writes nothing.
        let target = self.target_of(args);
        let mode: String = match args.get("verify_mode") {
            Some(Json::Str(s)) if !s.is_empty() => s.clone(),
            Some(v) if json_truthy(Some(v)) => py_str_of(v),
            _ => "check".to_string(),
        };
        if !matches!(mode.as_str(), "check" | "test" | "prove" | "none") {
            return Ok(err_dict(&format!("bad verify_mode '{}'", mode)));
        }
        let patches_arr: Vec<Json> = match args.get("patches") {
            Some(Json::Array(a)) if !a.is_empty() => a.clone(),
            _ => return Ok(err_dict("rift_tx needs a non-empty patches list")),
        };
        struct TxPatch {
            symbol: String,
            replacement: String,
            expect_hash: Option<String>,
        }
        let mut tpatches: Vec<TxPatch> = Vec::new();
        for p in &patches_arr {
            let sym = p.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
            if sym.is_empty() {
                return Ok(err_dict("each tx patch needs a symbol"));
            }
            tpatches.push(TxPatch {
                symbol: sym.to_string(),
                replacement: p
                    .get("replacement")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                expect_hash: p
                    .get("expect_hash")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            });
        }
        let verify = mode != "none";
        let lock_spec = arg_truthy(args, "lock_spec");

        fn tx_fail(mut pairs: Vec<(String, Json)>, verify: bool) -> Json {
            if !pairs.iter().any(|(k, _)| k == "applied") {
                pairs.push(("applied".to_string(), Json::Array(vec![])));
            }
            pairs.retain(|(k, _)| k != "rolled_back");
            pairs.push(("rolled_back".to_string(), Json::Bool(verify)));
            Json::Object(pairs)
        }
        fn agent_diags(diags: &[Diagnostic], filemap: &[(String, String)]) -> Vec<Json> {
            emit_diags(diags, filemap, true)
                .iter()
                .map(|l| Json::parse(l).unwrap_or(Json::Null))
                .collect()
        }

        enum TxPhase {
            Done(Json),
            Prepared {
                snapshot: (HashMap<String, String>, Vec<String>, Vec<IndexedItem>),
                seen: Vec<String>,
                hashes: Vec<(String, String)>,
                touched: Vec<String>,
                prepared_files: Vec<(String, FileAst)>,
                filemap: Vec<(String, String)>,
                parse_err: Option<Json>,
            },
        }

        let phase = self.with_store(&target, |store| -> CResult<TxPhase> {
            let mut seen: Vec<String> = Vec::new();
            let mut first_file = String::new();
            for p in &tpatches {
                let item = match store.resolve(&p.symbol) {
                    Some(it) => it.clone(),
                    None => {
                        return Ok(TxPhase::Done(obj(vec![
                            ("ok", Json::Bool(false)),
                            ("id", js("E090")),
                            (
                                "msg",
                                js(&format!(
                                    "E091: symbol '{}' not found",
                                    p.symbol
                                )),
                            ),
                        ])));
                    }
                };
                if seen.contains(&item.symbol) {
                    return Ok(TxPhase::Done(err_dict(&format!(
                        "duplicate symbol '{}' in tx",
                        item.symbol
                    ))));
                }
                if seen.is_empty() {
                    first_file = item.file.clone();
                }
                seen.push(item.symbol.clone());
            }
            let snapshot = store.snapshot();
            let mut hashes: Vec<(String, String)> = Vec::new();
            let mut touched: Vec<String> = Vec::new();
            for p in &tpatches {
                match store.patch(&p.symbol, &p.replacement, p.expect_hash.as_deref(), false) {
                    Ok(h) => {
                        if let Some(it) = store.resolve(&p.symbol) {
                            let (symq, ap) = (it.symbol.clone(), it.abspath.clone());
                            hashes.push((symq, h));
                            if !touched.contains(&ap) {
                                touched.push(ap);
                            }
                        }
                    }
                    Err(PatchError::Key(m)) => {
                        store.restore(snapshot.clone());
                        return Ok(TxPhase::Done(tx_fail(
                            vec![
                                ("ok".to_string(), Json::Bool(false)),
                                ("id".to_string(), js("E090")),
                                ("msg".to_string(), js(&keyerror_str(&m))),
                            ],
                            verify,
                        )));
                    }
                    Err(PatchError::Lex(e)) => {
                        store.restore(snapshot.clone());
                        let loc = format!(
                            "{}:{}:{}",
                            first_file, e.span.line, e.span.col
                        );
                        return Ok(TxPhase::Done(tx_fail(
                            vec![
                                ("ok".to_string(), Json::Bool(false)),
                                (
                                    "diagnostics".to_string(),
                                    Json::Array(vec![obj(vec![
                                        ("id", js(&e.code)),
                                        ("msg", js(&e.msg)),
                                        ("loc", js(&loc)),
                                    ])]),
                                ),
                            ],
                            verify,
                        )));
                    }
                    Err(PatchError::Io(m)) => {
                        store.restore(snapshot.clone());
                        return Ok(TxPhase::Done(tx_fail(
                            vec![
                                ("ok".to_string(), Json::Bool(false)),
                                ("error".to_string(), js(&m)),
                            ],
                            verify,
                        )));
                    }
                }
            }
            if !verify {
                for ap in &touched {
                    let text = store.files.get(ap).cloned().unwrap_or_default();
                    std::fs::write(ap, text)
                        .map_err(|e| CallErr::Msg(format!("{}", e)))?;
                }
                return Ok(TxPhase::Done(obj(vec![
                    ("ok", Json::Bool(true)),
                    (
                        "applied",
                        Json::Array(seen.iter().map(|s| js(s)).collect()),
                    ),
                    (
                        "hashes",
                        Json::Object(
                            hashes
                                .iter()
                                .map(|(k, v)| (k.clone(), js(v)))
                                .collect(),
                        ),
                    ),
                    ("diagnostics", Json::Array(vec![])),
                    ("rolled_back", Json::Bool(false)),
                ])));
            }
            let mut meta: HashMap<String, (String, String)> = HashMap::new();
            for it in &store.items {
                meta.insert(
                    it.abspath.clone(),
                    (it.module.clone(), it.file.clone()),
                );
            }
            let mut texts: Vec<(String, String, String, String)> = Vec::new();
            for (ap, text) in &store.files {
                if let Some((module, display)) = meta.get(ap) {
                    texts.push((
                        ap.clone(),
                        module.clone(),
                        display.clone(),
                        text.clone(),
                    ));
                }
            }
            let (prepared_files, filemap, parse_err) = Self::tx_prepare(&texts);
            Ok(TxPhase::Prepared {
                snapshot,
                seen,
                hashes,
                touched,
                prepared_files,
                filemap,
                parse_err,
            })
        })?;

        let (snapshot, seen, hashes, touched, mut prepared_files, filemap, parse_err) =
            match phase {
                TxPhase::Done(p) => return Ok(p),
                TxPhase::Prepared {
                    snapshot,
                    seen,
                    hashes,
                    touched,
                    prepared_files,
                    filemap,
                    parse_err,
                } => (
                    snapshot,
                    seen,
                    hashes,
                    touched,
                    prepared_files,
                    filemap,
                    parse_err,
                ),
            };

        let do_rollback =
            |snap: &(HashMap<String, String>, Vec<String>, Vec<IndexedItem>)| -> CResult<()> {
                let snap = snap.clone();
                self.with_store(&target, |store| {
                    store.restore(snap);
                    Ok(())
                })
            };
        let rollback_and_fail = |pairs: Vec<(String, Json)>| -> CResult<Json> {
            do_rollback(&snapshot)?;
            Ok(tx_fail(pairs, verify))
        };

        if let Some(perr) = parse_err {
            return rollback_and_fail(vec![
                ("ok".to_string(), Json::Bool(false)),
                (
                    "diagnostics".to_string(),
                    Json::Array(vec![perr]),
                ),
            ]);
        }

        let mut checker = prepare_program(&mut prepared_files);
        if lock_spec {
            let dir = rift_core::loader::target_dir(&target);
            let sds = rift_core::loader::spec_lock_diags(&checker.prog, &dir);
            if !sds.is_empty() {
                let dobjs = agent_diags(&sds, &filemap);
                return rollback_and_fail(vec![
                    ("ok".to_string(), Json::Bool(false)),
                    (
                        "diagnostics".to_string(),
                        Json::Array(dobjs),
                    ),
                ]);
            }
        }
        let mut vdiags = checker.check_program();
        if !vdiags.is_empty() {
            let dir = rift_core::loader::target_dir(&target);
            vdiags.extend(rift_core::loader::firewall_diags(&dir, &checker.prog));
        }
        if !vdiags.is_empty() {
            let dobjs = agent_diags(&vdiags, &filemap);
            return rollback_and_fail(vec![
                ("ok".to_string(), Json::Bool(false)),
                (
                    "diagnostics".to_string(),
                    Json::Array(dobjs),
                ),
            ]);
        }

        let mut result_pairs: Vec<(String, Json)> = vec![
            ("ok".to_string(), Json::Bool(true)),
            (
                "applied".to_string(),
                Json::Array(seen.iter().map(|s| js(s)).collect()),
            ),
            (
                "hashes".to_string(),
                Json::Object(
                    hashes
                        .iter()
                        .map(|(k, v)| (k.clone(), js(v)))
                        .collect(),
                ),
            ),
            ("diagnostics".to_string(), Json::Array(vec![])),
        ];

        if mode == "prove" {
            let entries = rift_interp::prove::prove_program(&checker.prog, true);
            let mut pdiags: Vec<Json> = Vec::new();
            let mut psummary: Vec<(String, Json)> = Vec::new();
            for entry in &entries {
                if !seen.contains(&entry.symbol) {
                    continue;
                }
                psummary.push((entry.symbol.clone(), js(&entry.status)));
                if entry.status != "proved" && entry.status != "skipped" {
                    for ob in &entry.detail {
                        if ob.status == "refuted" {
                            let mut d: Vec<(String, Json)> = vec![
                                (
                                    "id".to_string(),
                                    js(if ob.kind == "termination" {
                                        "E221"
                                    } else {
                                        "E230"
                                    }),
                                ),
                                ("sym".to_string(), js(&entry.symbol)),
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
                                d.push((
                                    "fix".to_string(),
                                    Json::Object(vec![("ins".to_string(), js(ins))]),
                                ));
                            }
                            pdiags.push(Json::Object(d));
                        }
                    }
                }
            }
            result_pairs.push(("prove".to_string(), Json::Object(psummary)));
            if !pdiags.is_empty() {
                for (k, v) in result_pairs.iter_mut() {
                    if k == "ok" {
                        *v = Json::Bool(false);
                    }
                    if k == "diagnostics" {
                        *v = Json::Array(pdiags.clone());
                    }
                }
                return rollback_and_fail(result_pairs);
            }
        }

        if mode == "test" {
            let filter = arg_filter(args, "filter");
            let t = self.tx_run_tests(&mut checker, filter.as_deref(), &target);
            let ok = matches!(t.get("ok"), Some(Json::Bool(true)));
            result_pairs.push(("test".to_string(), t));
            if !ok {
                for (k, v) in result_pairs.iter_mut() {
                    if k == "ok" {
                        *v = Json::Bool(false);
                    }
                }
                return rollback_and_fail(result_pairs);
            }
        }

        // All verification passed: write the touched files from the
        // patched store texts; on OSError restore the originals.
        let texts: Vec<(String, String)> = self.with_store(&target, |store| {
            Ok(touched
                .iter()
                .map(|ap| {
                    (
                        ap.clone(),
                        store.files.get(ap).cloned().unwrap_or_default(),
                    )
                })
                .collect())
        })?;
        let backups: Vec<(String, String)> = touched
            .iter()
            .map(|ap| {
                (
                    ap.clone(),
                    snapshot.0.get(ap).cloned().unwrap_or_default(),
                )
            })
            .collect();
        for (ap, text) in &texts {
            if let Err(e) = std::fs::write(ap, text) {
                for (bap, btext) in &backups {
                    let _ = std::fs::write(bap, btext);
                }
                return rollback_and_fail(vec![
                    ("ok".to_string(), Json::Bool(false)),
                    (
                        "error".to_string(),
                        js(&format!("tx write failed: {}", e)),
                    ),
                ]);
            }
        }
        result_pairs.push(("rolled_back".to_string(), Json::Bool(false)));
        Ok(Json::Object(result_pairs))
    }

    fn tool_refactor(&self, args: &Json) -> CResult<Json> {
        // v0.5 rename refactor: plan token edits over the store's
        // file texts (rift_core::refactor), verify the whole
        // program in memory (tx pattern), then write touched files
        // only on success; any failure restores the store snapshot
        // and writes nothing. dry_run verifies then restores.
        let target = self.target_of(args);
        let mode: String = match args.get("verify_mode") {
            Some(Json::Str(s)) if !s.is_empty() => s.clone(),
            Some(v) if json_truthy(Some(v)) => py_str_of(v),
            _ => "check".to_string(),
        };
        if !matches!(mode.as_str(), "check" | "test" | "prove" | "none") {
            return Ok(err_dict(&format!("bad verify_mode '{}'", mode)));
        }
        let dry_run = arg_truthy(args, "dry_run");
        let lock_spec = arg_truthy(args, "lock_spec");
        let verify = mode != "none";
        let symbol = arg_string(args, "symbol", "");
        let new_name = arg_string(args, "new_name", "");
        // op: "rename" (default) | "add_param" | "change_ret".
        // add_param needs param ("name: Type") + default (expr)
        // + optional position ("end" default | "start");
        // change_ret needs new_ret (type text). Both apply to fn
        // symbols only and splice the declaration plus every
        // recognized call site (change_ret: declaration only).
        let op = arg_string(args, "op", "rename");
        let param_decl = arg_string(args, "param", "");
        let default_expr = arg_string(args, "default", "");
        let position = arg_string(args, "position", "end");
        let new_ret = arg_string(args, "new_ret", "");
        if !matches!(op.as_str(), "rename" | "add_param" | "change_ret") {
            return Ok(err_dict(&format!(
                "E090: rift_refactor op must be rename|add_param|change_ret, not '{}'",
                op
            )));
        }
        if symbol.is_empty() {
            return Ok(err_dict("rift_refactor needs a symbol"));
        }
        if op == "rename" {
            if new_name.is_empty() {
                return Ok(err_dict("rift_refactor needs a new_name"));
            }
            if !rift_core::refactor::valid_new_name(&new_name) {
                return Ok(err_dict(&format!(
                    "E090: '{}' is not a valid identifier",
                    new_name
                )));
            }
        }
        let verb_key = match op.as_str() {
            "add_param" => "param_added",
            "change_ret" => "ret_changed",
            _ => "renamed",
        };

        fn agent_diags(diags: &[Diagnostic], filemap: &[(String, String)]) -> Vec<Json> {
            emit_diags(diags, filemap, true)
                .iter()
                .map(|l| Json::parse(l).unwrap_or(Json::Null))
                .collect()
        }

        enum RFPhase {
            Done(Json),
            Prepared {
                snapshot: (HashMap<String, String>, Vec<String>, Vec<IndexedItem>),
                old_qname: String,
                new_qname: String,
                touched: Vec<String>,
                metas: Vec<(String, String, String)>, // (abspath, module, display)
                edit_count: usize,
                prepared_files: Vec<(String, rift_core::ast::FileAst)>,
                filemap: Vec<(String, String)>,
                parse_err: Option<Json>,
            },
        }

        let phase = self.with_store(&target, |store| -> CResult<RFPhase> {
            let item: IndexedItem = match store.resolve(&symbol) {
                Some(it) => it.clone(),
                None => {
                    return Ok(RFPhase::Done(e090_dict(&format!(
                        "E091: symbol '{}' not found",
                        symbol
                    ))));
                }
            };
            if op != "rename" {
                if item.kind != "fn" {
                    return Ok(RFPhase::Done(err_dict(&format!(
                        "E090: rift_refactor {} applies to fn symbols, not '{}' ({})",
                        op, symbol, item.kind
                    ))));
                }
            } else if !matches!(item.kind.as_str(), "fn" | "type" | "enum") {
                return Ok(RFPhase::Done(err_dict(&format!(
                    "E090: rift_refactor renames fn/type/enum symbols, not '{}' ({})",
                    symbol, item.kind
                ))));
            }
            let new_qname = if op == "rename" {
                format!("{}::{}", item.module, new_name)
            } else {
                item.symbol.clone()
            };
            if op == "rename" && store.resolve(&new_qname).is_some() {
                return Ok(RFPhase::Done(err_dict(&format!(
                    "E090: symbol '{}' already exists",
                    new_qname
                ))));
            }
            let mut meta: HashMap<String, (String, String)> = HashMap::new();
            let mut defining: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for it in &store.items {
                meta.insert(
                    it.abspath.clone(),
                    (it.module.clone(), it.file.clone()),
                );
                if it.name == item.name && matches!(it.kind.as_str(), "fn" | "type" | "enum") {
                    defining.insert(it.module.clone());
                }
            }
            let mut files: Vec<rift_core::refactor::RenameFile> = Vec::new();
            let mut metas: Vec<(String, String, String)> = Vec::new();
            for (ap, text) in &store.files {
                if let Some((module, display)) = meta.get(ap) {
                    files.push(rift_core::refactor::RenameFile {
                        module: module.clone(),
                        abspath: ap.clone(),
                        src: text.clone(),
                    });
                    metas.push((ap.clone(), module.clone(), display.clone()));
                }
            }
            let plan = match op.as_str() {
                "add_param" => rift_core::refactor::plan_add_param(
                    &files,
                    &item.module,
                    &item.name,
                    &param_decl,
                    &default_expr,
                    &position,
                    &defining,
                ),
                "change_ret" => rift_core::refactor::plan_change_ret(
                    &files,
                    &item.module,
                    &item.name,
                    &new_ret,
                ),
                _ => rift_core::refactor::plan_rename(
                    &files,
                    &item.module,
                    &item.name,
                    &new_name,
                    &defining,
                ),
            };
            let plan = match plan {
                Ok(p) => p,
                Err(m) => return Ok(RFPhase::Done(err_dict(&format!("E090: {}", m)))),
            };
            let snapshot = store.snapshot();
            let mut by_ap: HashMap<String, String> = plan.new_srcs.iter().cloned().collect();
            let mut touched: Vec<String> = Vec::new();
            for (ap, text) in by_ap.drain() {
                store.files.insert(ap.clone(), text);
                touched.push(ap);
            }
            touched.sort();
            let touched_metas: Vec<(String, String, String)> = metas
                .iter()
                .filter(|(ap, _, _)| touched.contains(ap))
                .cloned()
                .collect();
            if !verify && !dry_run {
                // Blind write: no prepared texts needed.
                return Ok(RFPhase::Prepared {
                    snapshot,
                    old_qname: item.symbol.clone(),
                    new_qname,
                    touched,
                    metas: touched_metas,
                    edit_count: plan.edit_count,
                    prepared_files: Vec::new(),
                    filemap: Vec::new(),
                    parse_err: None,
                });
            }
            let mut texts: Vec<(String, String, String, String)> = Vec::new();
            for (ap, text) in &store.files {
                if let Some((module, display)) = meta.get(ap) {
                    texts.push((
                        ap.clone(),
                        module.clone(),
                        display.clone(),
                        text.clone(),
                    ));
                }
            }
            let (prepared_files, filemap, parse_err) = Self::tx_prepare(&texts);
            Ok(RFPhase::Prepared {
                snapshot,
                old_qname: item.symbol.clone(),
                new_qname,
                touched,
                metas: touched_metas,
                edit_count: plan.edit_count,
                prepared_files,
                filemap,
                parse_err,
            })
        })?;

        let (snapshot, old_qname, new_qname, touched, metas, edit_count, mut prepared_files, filemap, parse_err) =
            match phase {
                RFPhase::Done(p) => return Ok(p),
                RFPhase::Prepared {
                    snapshot,
                    old_qname,
                    new_qname,
                    touched,
                    metas,
                    edit_count,
                    prepared_files,
                    filemap,
                    parse_err,
                } => (
                    snapshot,
                    old_qname,
                    new_qname,
                    touched,
                    metas,
                    edit_count,
                    prepared_files,
                    filemap,
                    parse_err,
                ),
            };
        let files_disp: Vec<Json> = metas.iter().map(|(_, _, d)| js(d)).collect();
        let snap_type = snapshot.clone();
        let do_rollback = |snap: &(HashMap<String, String>, Vec<String>, Vec<IndexedItem>)| -> CResult<()> {
            let snap = snap.clone();
            self.with_store(&target, |store| {
                store.restore(snap);
                Ok(())
            })
        };
        macro_rules! rf_fail {
            ($pairs:expr) => {{
                do_rollback(&snap_type)?;
                let mut pairs = $pairs;
                pairs.push(("rolled_back".to_string(), Json::Bool(true)));
                return Ok(Json::Object(pairs));
            }};
        }

        let mut extra_pairs: Vec<(String, Json)> =
            vec![("op".to_string(), js(&op))];
        match op.as_str() {
            "add_param" => {
                extra_pairs.push(("param".to_string(), js(&param_decl)));
                extra_pairs.push(("default".to_string(), js(&default_expr)));
            }
            "change_ret" => {
                extra_pairs.push(("new_ret".to_string(), js(&new_ret)));
            }
            _ => {}
        }
        if verify {
            if let Some(perr) = parse_err {
                rf_fail!(vec![
                    ("ok".to_string(), Json::Bool(false)),
                    (verb_key.to_string(), js(&old_qname)),
                    ("to".to_string(), js(&new_qname)),
                    ("diagnostics".to_string(), Json::Array(vec![perr])),
                ]);
            }
            let mut checker = prepare_program(&mut prepared_files);
            if lock_spec {
                let dir = rift_core::loader::target_dir(&target);
                let sds = rift_core::loader::spec_lock_diags(&checker.prog, &dir);
                if !sds.is_empty() {
                    let dobjs = agent_diags(&sds, &filemap);
                    rf_fail!(vec![
                        ("ok".to_string(), Json::Bool(false)),
                        (verb_key.to_string(), js(&old_qname)),
                        ("to".to_string(), js(&new_qname)),
                        ("diagnostics".to_string(), Json::Array(dobjs)),
                    ]);
                }
            }
            let mut vdiags = checker.check_program();
            if !vdiags.is_empty() {
                let dir = rift_core::loader::target_dir(&target);
                vdiags.extend(rift_core::loader::firewall_diags(&dir, &checker.prog));
            }
            if !vdiags.is_empty() {
                let dobjs = agent_diags(&vdiags, &filemap);
                rf_fail!(vec![
                    ("ok".to_string(), Json::Bool(false)),
                    (verb_key.to_string(), js(&old_qname)),
                    ("to".to_string(), js(&new_qname)),
                    ("diagnostics".to_string(), Json::Array(dobjs)),
                ]);
            }
            if mode == "prove" {
                let entries = rift_interp::prove::prove_program(&checker.prog, true);
                let mut pdiags: Vec<Json> = Vec::new();
                let mut status = "skipped".to_string();
                for entry in &entries {
                    if entry.symbol == new_qname {
                        status = entry.status.clone();
                        for ob in &entry.detail {
                            if ob.status == "refuted" {
                                let mut d: Vec<(String, Json)> = vec![
                                    (
                                        "id".to_string(),
                                        js(if ob.kind == "termination" {
                                            "E221"
                                        } else {
                                            "E230"
                                        }),
                                    ),
                                    ("sym".to_string(), js(&new_qname)),
                                    ("kind".to_string(), js(&ob.kind)),
                                    ("line".to_string(), Json::Int(ob.line as i128)),
                                    ("msg".to_string(), js(&ob.msg)),
                                ];
                                if let Some(ins) = &ob.fix {
                                    d.push((
                                        "fix".to_string(),
                                        obj(vec![("ins", js(ins))]),
                                    ));
                                }
                                pdiags.push(Json::Object(d));
                            }
                        }
                    }
                }
                extra_pairs.push(("prove".to_string(), js(&status)));
                if !pdiags.is_empty() {
                    let mut pairs: Vec<(String, Json)> = vec![
                        ("ok".to_string(), Json::Bool(false)),
                        (verb_key.to_string(), js(&old_qname)),
                        ("to".to_string(), js(&new_qname)),
                        ("diagnostics".to_string(), Json::Array(pdiags)),
                    ];
                    pairs.extend(extra_pairs);
                    rf_fail!(pairs);
                }
            }
            if mode == "test" {
                let filter = arg_filter(args, "filter");
                let t = self.tx_run_tests(&mut checker, filter.as_deref(), &target);
                let tok = matches!(t.get("ok"), Some(Json::Bool(true)));
                extra_pairs.push(("test".to_string(), t));
                if !tok {
                    let mut pairs: Vec<(String, Json)> = vec![
                        ("ok".to_string(), Json::Bool(false)),
                        (verb_key.to_string(), js(&old_qname)),
                        ("to".to_string(), js(&new_qname)),
                        ("diagnostics".to_string(), Json::Array(vec![])),
                    ];
                    pairs.extend(extra_pairs);
                    rf_fail!(pairs);
                }
            }
            if dry_run {
                do_rollback(&snap_type)?;
                let mut pairs: Vec<(String, Json)> = vec![
                    ("ok".to_string(), Json::Bool(true)),
                    ("dry_run".to_string(), Json::Bool(true)),
                    (verb_key.to_string(), js(&old_qname)),
                    ("to".to_string(), js(&new_qname)),
                    ("files".to_string(), Json::Array(files_disp.clone())),
                    ("edits".to_string(), Json::Int(edit_count as i128)),
                    ("diagnostics".to_string(), Json::Array(vec![])),
                    ("rolled_back".to_string(), Json::Bool(true)),
                ];
                pairs.extend(extra_pairs);
                return Ok(Json::Object(pairs));
            }
        }

        if dry_run {
            // verify_mode=none + dry_run reaches here (the verify
            // block returns earlier for checked modes).
            do_rollback(&snap_type)?;
            return Ok(obj(vec![
                ("ok", Json::Bool(true)),
                ("dry_run", Json::Bool(true)),
                (verb_key, js(&old_qname)),
                ("to", js(&new_qname)),
                ("files", Json::Array(files_disp)),
                ("edits", Json::Int(edit_count as i128)),
                ("diagnostics", Json::Array(vec![])),
                ("rolled_back", Json::Bool(true)),
            ]));
        }

        // Write touched files from the (mutated) store texts; on
        // OSError restore the on-disk originals and roll back.
        let texts: Vec<(String, String)> = self.with_store(&target, |store| {
            Ok(touched
                .iter()
                .map(|ap| {
                    (
                        ap.clone(),
                        store.files.get(ap).cloned().unwrap_or_default(),
                    )
                })
                .collect())
        })?;
        let backups: Vec<(String, String)> = touched
            .iter()
            .map(|ap| {
                (
                    ap.clone(),
                    snapshot.0.get(ap).cloned().unwrap_or_default(),
                )
            })
            .collect();
        for (ap, text) in &texts {
            if let Err(e) = std::fs::write(ap, text) {
                for (bap, btext) in &backups {
                    let _ = std::fs::write(bap, btext);
                }
                rf_fail!(vec![
                    ("ok".to_string(), Json::Bool(false)),
                    (verb_key.to_string(), js(&old_qname)),
                    ("to".to_string(), js(&new_qname)),
                    (
                        "error".to_string(),
                        js(&format!("rift_refactor write failed: {}", e)),
                    ),
                    ("diagnostics".to_string(), Json::Array(vec![])),
                ]);
            }
        }
        // Re-index touched files so later resolves see the new name.
        let metas2 = metas.clone();
        let texts2: Vec<(String, String)> = texts.clone();
        let _ = self.with_store(&target, |store| {
            for (ap, module, display) in &metas2 {
                if let Some(text) = texts2.iter().find(|(a, _)| a == ap).map(|(_, t)| t) {
                    let _ = store.index_file(module, display, ap, text);
                }
            }
            Ok(())
        });
        let mut pairs: Vec<(String, Json)> = vec![
            ("ok".to_string(), Json::Bool(true)),
            (verb_key.to_string(), js(&old_qname)),
            ("to".to_string(), js(&new_qname)),
            ("files".to_string(), Json::Array(files_disp)),
            ("edits".to_string(), Json::Int(edit_count as i128)),
            ("diagnostics".to_string(), Json::Array(vec![])),
            ("rolled_back".to_string(), Json::Bool(false)),
        ];
        pairs.extend(extra_pairs);
        Ok(Json::Object(pairs))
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

/// Signature line of a slice: slices carry `# SLICE`/`# sig`
/// header lines before the source, so take the first `fn ` line.
fn slice_signature(slice_text: &str) -> String {
    for ln in slice_text.lines() {
        let t = ln.trim_start();
        if t.starts_with("fn ") {
            return t.trim().to_string();
        }
    }
    slice_text.lines().next().unwrap_or("").trim().to_string()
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
