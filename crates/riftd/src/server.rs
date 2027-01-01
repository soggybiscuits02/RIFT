//! riftd — RIFT daemon + dev-mcp stdio server (docs/rust-port.md §5).
//!
//! - `riftd daemon <socket> [target]` — NDJSON-over-AF_UNIX tool
//!   server, byte-compatible with `devmcp.serve_daemon`.
//! - `riftd mcp [target]` — MCP stdio (JSON-RPC 2.0) serving the
//!   dev tools, replacing `rift dev-mcp` drop-in.
//!
//! The Python daemon socket for test/prove/mutate proxying (§5.3)
//! comes from `--python-sock <path>` or env `RIFT_PYTHON_DAEMON_SOCK`.

use crate::devmcp::{dev_tools, DevMcp};
use rift_core::json::Json;
use rift_core::loader::{json_truthy, py_str_of};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
/// AF_UNIX sockets do not exist on Windows: serve_daemon is a stub
/// there (clients fall back to in-process checks). This alias keeps
/// handle_conn's signature compiling; it is never connected on
/// non-unix platforms.
#[cfg(not(unix))]
type UnixStream = std::net::TcpStream;
use std::sync::Arc;

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn js(s: &str) -> Json {
    Json::Str(s.to_string())
}

pub fn real_main() -> i32 {
    let argv: Vec<String> = std::env::args().collect();
    let mut python_sock: Option<String> = std::env::var("RIFT_PYTHON_DAEMON_SOCK")
        .ok()
        .filter(|s| !s.is_empty());
    let mut args: Vec<String> = Vec::new();
    let mut i = 1;
    while i < argv.len() {
        if argv[i] == "--python-sock" && i + 1 < argv.len() {
            python_sock = Some(argv[i + 1].clone());
            i += 2;
        } else {
            args.push(argv[i].clone());
            i += 1;
        }
    }
    match args.first().map(|s| s.as_str()) {
        Some("daemon") => {
            let sock = match args.get(1) {
                Some(s) => s.clone(),
                None => {
                    eprintln!("usage: riftd daemon <socket> [target]");
                    return 2;
                }
            };
            let target = args.get(2).cloned().unwrap_or_else(|| ".".to_string());
            serve_daemon(&sock, &target, python_sock)
        }
        Some("mcp") => {
            let target = args.get(1).cloned().unwrap_or_else(|| ".".to_string());
            serve_mcp_stdio(&target, python_sock)
        }
        _ => {
            eprintln!("usage: riftd daemon <socket> [target]\n       riftd mcp [target]");
            2
        }
    }
}

// ---------------------------------------------------------------- daemon
pub fn serve_daemon(sock_path: &str, default_target: &str, python_sock: Option<String>) -> i32 {
    #[cfg(not(unix))]
    {
        let _ = (sock_path, default_target, python_sock);
        eprintln!(
            "rift daemon: AF_UNIX sockets are unavailable on this platform; \
             checks run in-process instead (see RIFT_NO_DAEMON)"
        );
        3
    }
    #[cfg(unix)]
    {
    let dev = Arc::new(DevMcp::new(default_target, python_sock));
    let path = std::path::Path::new(sock_path);
    if path.exists() {
        if let Err(e) = std::fs::remove_file(path) {
            eprintln!("{}", e);
            return 1;
        }
    }
    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    // Blocking accept on its own thread (instant wakeup); the main
    // thread only enforces the idle-exit timer via channel timeout.
    // (A poll loop here previously added up to 50ms to every call.)
    let (tx, rx) = std::sync::mpsc::channel::<UnixStream>();
    std::thread::spawn(move || loop {
        match listener.accept() {
            Ok((conn, _)) => {
                if tx.send(conn).is_err() {
                    break;
                }
            }
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    });
    // Idle-exit so auto-daemonized riftd processes do not linger
    // forever (RIFT_DAEMON_IDLE_SECS, default 900s = 15m; 0 disables).
    let idle_limit: u64 = std::env::var("RIFT_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(900);
    let mut last = std::time::Instant::now();
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(conn) => {
                last = std::time::Instant::now();
                let dev = dev.clone();
                std::thread::spawn(move || handle_conn(conn, dev));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if idle_limit > 0 && last.elapsed().as_secs() >= idle_limit {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    0
    }
}

fn handle_conn(conn: UnixStream, dev: Arc<DevMcp>) {
    let mut writer = match conn.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match Json::parse(trimmed) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let tool = match req.get("tool") {
            Some(Json::Str(s)) => s.clone(),
            Some(v) => py_str_of(v),
            None => String::new(),
        };
        let arguments = match req.get("arguments") {
            Some(v) if json_truthy(Some(v)) => v.clone(),
            _ => Json::Object(vec![]),
        };
        let result = match dev.call(&tool, &arguments) {
            Ok(v) => v,
            Err(e) => obj(vec![("ok", Json::Bool(false)), ("error", js(&e))]),
        };
        let id = req.get("id").cloned().unwrap_or(Json::Null);
        let resp = obj(vec![("id", id), ("result", result)]);
        if writer
            .write_all(format!("{}\n", resp.dumps(true)).as_bytes())
            .is_err()
        {
            break;
        }
        if writer.flush().is_err() {
            break;
        }
    }
}

// ---------------------------------------------------------------- MCP stdio
pub fn serve_mcp_stdio(default_target: &str, python_sock: Option<String>) -> i32 {
    let dev = DevMcp::new(default_target, python_sock);
    let tools = dev_tools();
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match Json::parse(trimmed) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let method = match req.get("method") {
            Some(Json::Str(s)) => s.clone(),
            Some(v) => py_str_of(v),
            None => String::new(),
        };
        let rid = req.get("id").cloned().unwrap_or(Json::Null);
        let has_id = !matches!(req.get("id"), None | Some(Json::Null));
        let params = match req.get("params") {
            Some(v) if json_truthy(Some(v)) => v.clone(),
            _ => Json::Object(vec![]),
        };
        let send = |resp: Json, out: &mut dyn Write| {
            let _ = writeln!(out, "{}", resp.dumps(true));
            let _ = out.flush();
        };
        if method == "initialize" {
            send(
                obj(vec![
                    ("jsonrpc", js("2.0")),
                    ("id", rid.clone()),
                    (
                        "result",
                        obj(vec![
                            ("protocolVersion", js("2024-11-05")),
                            ("capabilities", obj(vec![("tools", obj(vec![]))])),
                            (
                                "serverInfo",
                                obj(vec![
                                    ("name", js("rift-dev-mcp")),
                                    ("version", js("0.5.1")),
                                ]),
                            ),
                        ]),
                    ),
                ]),
                &mut out,
            );
        } else if method == "ping" {
            send(
                obj(vec![
                    ("jsonrpc", js("2.0")),
                    ("id", rid.clone()),
                    ("result", obj(vec![])),
                ]),
                &mut out,
            );
        } else if method == "tools/list" {
            send(
                obj(vec![
                    ("jsonrpc", js("2.0")),
                    ("id", rid.clone()),
                    ("result", obj(vec![("tools", tools.clone())])),
                ]),
                &mut out,
            );
        } else if method == "tools/call" {
            let name = match params.get("name") {
                Some(Json::Str(s)) => s.clone(),
                Some(v) => py_str_of(v),
                None => String::new(),
            };
            let arguments = match params.get("arguments") {
                Some(v) if json_truthy(Some(v)) => v.clone(),
                _ => Json::Object(vec![]),
            };
            match dev.call(&name, &arguments) {
                Err(e) => {
                    send(
                        obj(vec![
                            ("jsonrpc", js("2.0")),
                            ("id", rid.clone()),
                            (
                                "result",
                                obj(vec![
                                    ("isError", Json::Bool(true)),
                                    (
                                        "content",
                                        Json::Array(vec![obj(vec![
                                            ("type", js("text")),
                                            ("text", js(&format!("internal: {}", e))),
                                        ])]),
                                    ),
                                ]),
                            ),
                        ]),
                        &mut out,
                    );
                }
                Ok(Json::Str(text)) => {
                    send(
                        obj(vec![
                            ("jsonrpc", js("2.0")),
                            ("id", rid.clone()),
                            (
                                "result",
                                obj(vec![
                                    (
                                        "content",
                                        Json::Array(vec![obj(vec![
                                            ("type", js("text")),
                                            ("text", js(&text)),
                                        ])]),
                                    ),
                                    (
                                        "structuredContent",
                                        obj(vec![("text", js(&text))]),
                                    ),
                                    ("isError", Json::Bool(false)),
                                ]),
                            ),
                        ]),
                        &mut out,
                    );
                }
                Ok(other) => {
                    let text = other.dumps(false);
                    send(
                        obj(vec![
                            ("jsonrpc", js("2.0")),
                            ("id", rid.clone()),
                            (
                                "result",
                                obj(vec![
                                    (
                                        "content",
                                        Json::Array(vec![obj(vec![
                                            ("type", js("text")),
                                            ("text", js(&text)),
                                        ])]),
                                    ),
                                    ("structuredContent", other),
                                    ("isError", Json::Bool(false)),
                                ]),
                            ),
                        ]),
                        &mut out,
                    );
                }
            }
        } else if !has_id {
            continue; // notification
        } else {
            send(
                obj(vec![
                    ("jsonrpc", js("2.0")),
                    ("id", rid.clone()),
                    (
                        "error",
                        obj(vec![
                            ("code", Json::Int(-32601)),
                            ("message", js(&format!("method not found: {}", method))),
                        ]),
                    ),
                ]),
                &mut out,
            );
        }
    }
    0
}
