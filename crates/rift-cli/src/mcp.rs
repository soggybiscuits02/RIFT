//! `rift mcp` + `rift tools` — Rust transcription of
//! `src/rift/mcp.py` (byte-identical). Any `pub fn` marked `@tool`
//! is exported as an MCP tool with a JSON Schema derived from its
//! static (checker) signature. Stdio transport, JSON-RPC 2.0
//! (initialize / tools/list / tools/call / ping), executed over the
//! native `rift-interp` machine exactly like every other engine.

use rift_core::json::{dumps_str, py_float_repr, Json};
use rift_core::types::{Prog, Ty};
use rift_interp::machine::Machine;
use rift_interp::val::{self, Value};
use rift_rir::RirFn;
use std::collections::HashMap;
use std::io::{BufRead, Write};

fn s(v: &str) -> Json {
    Json::Str(v.to_string())
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// `mcp.ty_to_schema` over the checker's static types.
pub fn ty_to_schema(ty: &Ty, prog: &Prog) -> Json {
    match ty {
        Ty::Int(_, _) => obj(vec![("type", s("integer"))]),
        Ty::Float(_) => obj(vec![("type", s("number"))]),
        Ty::Bool => obj(vec![("type", s("boolean"))]),
        Ty::Str | Ty::Bytes => obj(vec![("type", s("string"))]),
        Ty::Void => obj(vec![("type", s("null"))]),
        Ty::Any => Json::Object(vec![]),
        Ty::List(inner) | Ty::VecT(inner, _) => obj(vec![
            ("type", s("array")),
            ("items", ty_to_schema(inner, prog)),
        ]),
        Ty::Opt(inner) => obj(vec![(
            "anyOf",
            Json::Array(vec![ty_to_schema(inner, prog), obj(vec![("type", s("null"))])]),
        )]),
        Ty::Enum(_, variants) => obj(vec![
            ("type", s("string")),
            (
                "enum",
                Json::Array(variants.iter().map(|v| s(v)).collect()),
            ),
        ]),
        Ty::Struct(name) => {
            let mut fields: Vec<(String, Json)> = Vec::new();
            let mut required: Vec<Json> = Vec::new();
            if let Some(flist) = prog.struct_field_ty(name) {
                for (fname, fty) in flist {
                    fields.push((fname.clone(), ty_to_schema(fty, prog)));
                    required.push(s(fname));
                }
            }
            obj(vec![
                ("type", s("object")),
                ("properties", Json::Object(fields)),
                ("required", Json::Array(required)),
                ("additionalProperties", Json::Bool(false)),
            ])
        }
        Ty::Refined(base, (lo, hi), _, _) => {
            // base_of: one level of unwrapping (types.base_of)
            let mut schema = ty_to_schema(base, prog);
            if matches!(&**base, Ty::Int(_, _)) {
                if let Json::Object(pairs) = &mut schema {
                    if *lo > -100_000_000_000_000_000_000_000_000_000i128 {
                        pairs.push(("minimum".to_string(), Json::Int(*lo)));
                    }
                    pairs.push(("maximum".to_string(), Json::Int(*hi)));
                }
            }
            schema
        }
        _ => Json::Object(vec![]),
    }
}

/// `mcp.build_tools`: `@tool` pub fns in sorted-qname order, with
/// the `_symbol` key (stripped by `public_tools`).
pub fn build_tools(prog: &Prog) -> Vec<Json> {
    let mut qnames: Vec<&String> = prog.fns.keys().collect();
    qnames.sort();
    let mut tools = Vec::new();
    for qname in qnames {
        let sig = &prog.fns[qname];
        let decl = match &sig.decl {
            Some(d) => d,
            None => continue,
        };
        if !decl.pub_ {
            continue;
        }
        if !decl.attrs.iter().any(|a| a.name == "tool") {
            continue;
        }
        let mut props: Vec<(String, Json)> = Vec::new();
        let mut required: Vec<Json> = Vec::new();
        for (pname, pty, _own, _sec) in &sig.params {
            props.push((pname.clone(), ty_to_schema(pty, prog)));
            required.push(s(pname));
        }
        let effects = if sig.effects.is_empty() {
            "pure".to_string()
        } else {
            sig.effects.iter().cloned().collect::<Vec<_>>().join(",")
        };
        tools.push(obj(vec![
            ("name", s(&decl.name)),
            (
                "description",
                s(&format!("RIFT tool {} effects={}", qname, effects)),
            ),
            (
                "inputSchema",
                obj(vec![
                    ("type", s("object")),
                    ("properties", Json::Object(props)),
                    ("required", Json::Array(required)),
                    ("additionalProperties", Json::Bool(false)),
                ]),
            ),
            ("_symbol", s(qname)),
        ]));
    }
    tools
}

/// `mcp.public_tools`: drop `_`-prefixed keys (i.e. `_symbol`).
pub fn public_tools(tools: &[Json]) -> Vec<Json> {
    tools
        .iter()
        .map(|t| match t {
            Json::Object(pairs) => Json::Object(
                pairs
                    .iter()
                    .filter(|(k, _)| !k.starts_with('_'))
                    .cloned()
                    .collect(),
            ),
            other => other.clone(),
        })
        .collect()
}

/// `runtime.fmt_value` (invariant: depth cap, Task rendering).
pub fn fmt_value(v: &Value) -> String {
    fmt_depth(v, 0)
}

fn fmt_depth(v: &Value, depth: usize) -> String {
    if let Value::Ptr(addr) = v {
        return format!("ptr(0x{:x})", addr);
    }
    if let Value::Dict(rc) = v {
        let d = rc.borrow();
        let get = |key: &str| {
            d.iter()
                .find(|(k, _)| matches!(k, Value::Str(s) if s == key))
                .map(|(_, val)| val.clone())
        };
        if matches!(get("__type__"), Some(Value::Str(s)) if s == "Task") {
            let done = get("done");
            let st = if matches!(&done, Some(x) if val::truthy(x)) {
                "done".to_string()
            } else {
                let state = get("state").unwrap_or(Value::Int(0));
                format!("state={}", val::py_str(&state))
            };
            return format!("Task({})", st);
        }
    }
    if depth > 8 {
        return "...".to_string();
    }
    match v {
        Value::None => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Enum(name) => name.clone(),
        Value::Float(f) => py_float_repr(*f),
        Value::Str(s) => s.clone(),
        Value::Bytes(b) => val::decode_replace(b),
        Value::List(rc) => {
            let items: Vec<String> = rc
                .borrow()
                .iter()
                .map(|x| fmt_depth(x, depth + 1))
                .collect();
            format!("[{}]", items.join(", "))
        }
        Value::Dict(rc) => {
            let d = rc.borrow();
            let items: Vec<String> = d
                .iter()
                .filter(|(k, _)| !matches!(k, Value::Str(s) if s == "__type__"))
                .map(|(k, x)| format!("{}: {}", val::py_str(k), fmt_depth(x, depth + 1)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        _ => val::py_str(v),
    }
}

/// Python `json.dumps(obj, indent=2, ensure_ascii=False)`.
pub fn dumps_indent2(j: &Json) -> String {
    let mut out = String::new();
    write_indent(j, 0, &mut out);
    out
}

fn write_indent(j: &Json, level: usize, out: &mut String) {
    match j {
        Json::Object(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&"  ".repeat(level + 1));
                out.push_str(&dumps_str(k, false));
                out.push_str(": ");
                write_indent(v, level + 1, out);
            }
            out.push('\n');
            out.push_str(&"  ".repeat(level));
            out.push('}');
        }
        Json::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&"  ".repeat(level + 1));
                write_indent(v, level + 1, out);
            }
            out.push('\n');
            out.push_str(&"  ".repeat(level));
            out.push(']');
        }
        _ => out.push_str(&j.dumps(false)),
    }
}

fn call_symbol(
    prog: &Prog,
    fns: &[(String, RirFn)],
    symbol: &str,
    args: Vec<Value>,
) -> Result<Value, rift_interp::RiftTrap> {
    // cli.cmd_mcp's call_fn: Ctx(fuel=10M, deterministic=True,
    // fs_root=cwd, net_allowed=("Net" in effects), seed=0),
    // Machine(prog, fns, ctx, enforce_contracts=True).
    let net_allowed = prog
        .fns
        .get(symbol)
        .map(|sig| sig.effects.contains("Net"))
        .unwrap_or(false);
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    let ctx = rift_interp::make_ctx(
        Some(10_000_000),
        None,
        true,
        0,
        Some(cwd),
        net_allowed,
        0,
        Vec::new(),
    );
    let mut machine = Machine::new(Some(prog), fns.to_vec(), ctx, true);
    machine.call_checked(symbol, args)
}

/// `mcp.serve_stdio` (default tools/call path; `rift mcp` passes no
/// `call_tool` override).
pub fn serve_stdio(
    prog: &Prog,
    fns: &[(String, RirFn)],
    out: &mut dyn Write,
    input: &mut dyn BufRead,
) -> i32 {
    let tools = build_tools(prog);
    let server_name = "rift-mcp";
    let mut by_name: HashMap<String, Json> = HashMap::new();
    for t in &tools {
        if let Some(n) = t.get("name").and_then(|x| x.as_str()) {
            by_name.insert(n.to_string(), t.clone());
        }
    }
    let send = |out: &mut dyn Write, o: &Json| {
        let _ = writeln!(out, "{}", o.dumps(true));
        let _ = out.flush();
    };
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let req = match Json::parse(text) {
            Ok(j) => j,
            Err(_) => continue,
        };
        let method = req
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let rid = req.get("id").cloned().unwrap_or(Json::Null);
        let rid_none = matches!(req.get("id"), None | Some(Json::Null));
        let params = req.get("params").cloned();
        match method.as_str() {
            "initialize" => {
                let resp = obj(vec![
                    ("jsonrpc", s("2.0")),
                    ("id", rid),
                    (
                        "result",
                        obj(vec![
                            ("protocolVersion", s("2024-11-05")),
                            ("capabilities", obj(vec![("tools", obj(vec![]))])),
                            (
                                "serverInfo",
                                obj(vec![
                                    ("name", s(server_name)),
                                    ("version", s("0.5.1")),
                                ]),
                            ),
                        ]),
                    ),
                ]);
                send(out, &resp);
            }
            "ping" => {
                let resp = obj(vec![
                    ("jsonrpc", s("2.0")),
                    ("id", rid),
                    ("result", obj(vec![])),
                ]);
                send(out, &resp);
            }
            "tools/list" => {
                let resp = obj(vec![
                    ("jsonrpc", s("2.0")),
                    ("id", rid),
                    (
                        "result",
                        obj(vec![("tools", Json::Array(public_tools(&tools)))]),
                    ),
                ]);
                send(out, &resp);
            }
            "tools/call" => {
                let p = params.clone().unwrap_or(Json::Object(vec![]));
                let name = p
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let arguments = p.get("arguments").cloned().unwrap_or(Json::Object(vec![]));
                let result = match by_name.get(&name) {
                    None => obj(vec![
                        ("isError", Json::Bool(true)),
                        (
                            "content",
                            Json::Array(vec![obj(vec![
                                ("type", s("text")),
                                ("text", s(&format!("unknown tool '{}'", name))),
                            ])]),
                        ),
                    ]),
                    Some(tool) => {
                        let symbol = tool
                            .get("_symbol")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let order: Vec<String> = match tool.get("inputSchema") {
                            Some(schema) => match schema.get("properties") {
                                Some(Json::Object(pairs)) => {
                                    pairs.iter().map(|(k, _)| k.clone()).collect()
                                }
                                _ => Vec::new(),
                            },
                            None => Vec::new(),
                        };
                        let args: Vec<Value> = order
                            .iter()
                            .map(|pname| {
                                let raw =
                                    arguments.get(pname).cloned().unwrap_or(Json::Null);
                                val::from_json_raw(&raw)
                            })
                            .collect();
                        match call_symbol(prog, fns, &symbol, args) {
                            Ok(v) => obj(vec![
                                (
                                    "content",
                                    Json::Array(vec![obj(vec![
                                        ("type", s("text")),
                                        ("text", s(&fmt_value(&v))),
                                    ])]),
                                ),
                                ("structuredContent", val::jsonable(&v)),
                                ("isError", Json::Bool(false)),
                            ]),
                            Err(t) => obj(vec![
                                ("isError", Json::Bool(true)),
                                (
                                    "content",
                                    Json::Array(vec![obj(vec![
                                        ("type", s("text")),
                                        ("text", s(&format!("{}: {}", t.code, t.msg))),
                                    ])]),
                                ),
                            ]),
                        }
                    }
                };
                let resp = obj(vec![
                    ("jsonrpc", s("2.0")),
                    ("id", rid),
                    ("result", result),
                ]);
                send(out, &resp);
            }
            _ => {
                if rid_none {
                    continue; // notification
                }
                let resp = obj(vec![
                    ("jsonrpc", s("2.0")),
                    ("id", rid),
                    (
                        "error",
                        obj(vec![
                            ("code", Json::Int(-32601)),
                            (
                                "message",
                                s(&format!("method not found: {}", method)),
                            ),
                        ]),
                    ),
                ]);
                send(out, &resp);
            }
        }
    }
    0
}
