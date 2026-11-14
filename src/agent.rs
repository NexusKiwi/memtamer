//! AI agent access (MCP).
//!
//! `memtamer --mcp` is a stdio MCP server that an agent (Claude Code etc.)
//! launches. It has no memory access itself: every tool call is forwarded as
//! one JSON line over a private Unix socket to the running memtamer window,
//! which executes it on the UI thread (through the anti-cheat guard, with
//! write approval), so the user sees everything the agent does.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

pub fn socket_path() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d).join("memtamer.sock"),
        _ => PathBuf::from(format!("/tmp/memtamer-{}.sock", unsafe { libc::getuid() })),
    }
}

/// A tool call waiting for the UI thread.
pub struct Request {
    pub tool: String,
    pub args: Value,
    pub reply: Sender<Result<String, String>>,
}

/// GUI side: accept connections on the socket and forward requests.
/// `wake` is called so the (possibly idle) UI repaints and handles them.
pub fn start_server(wake: Arc<Mutex<Option<eframe::egui::Context>>>) -> Option<Receiver<Request>> {
    let path = socket_path();
    // A live socket means another memtamer window owns agent access.
    if UnixStream::connect(&path).is_ok() {
        crate::log!("agent: another memtamer instance already serves {}", path.display());
        return None;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            crate::log!("agent: can't bind {}: {e}", path.display());
            return None;
        }
    };
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let tx = tx.clone();
            let wake = wake.clone();
            std::thread::spawn(move || serve_conn(conn, tx, wake));
        }
    });
    crate::log!("agent: listening on {}", path.display());
    Some(rx)
}

fn serve_conn(conn: UnixStream, tx: Sender<Request>, wake: Arc<Mutex<Option<eframe::egui::Context>>>) {
    let Ok(mut out) = conn.try_clone() else { return };
    for line in BufReader::new(conn).lines() {
        let Ok(line) = line else { break };
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(v) => {
                let (rtx, rrx) = mpsc::channel();
                let req = Request {
                    tool: v["tool"].as_str().unwrap_or("").to_string(),
                    args: v["args"].clone(),
                    reply: rtx,
                };
                if tx.send(req).is_err() {
                    break;
                }
                if let Some(c) = wake.lock().unwrap().as_ref() {
                    c.request_repaint();
                }
                // May wait for the user to approve a write.
                rrx.recv().unwrap_or(Err("memtamer closed".into()))
            }
            Err(e) => Err(format!("bad request: {e}")),
        };
        let msg = match reply {
            Ok(t) => json!({"ok": true, "text": t}),
            Err(t) => json!({"ok": false, "text": t}),
        };
        if writeln!(out, "{msg}").is_err() {
            break;
        }
    }
}

// ------------------------------------------------------------------ MCP bridge

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": {"type": "object", "properties": props, "required": required}
    })
}

pub fn tool_list() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let n = |d: &str| json!({"type": "integer", "description": d});
    json!([
        tool("status", "memtamer status: attached game, anti-cheat guard, agent permissions, Unreal reader state. Call this first.", json!({}), &[]),
        tool("list_games", "Running Proton/Wine games that memtamer can attach to.", json!({}), &[]),
        tool("attach", "Attach memtamer to a running game by pid (refused if any anti-cheat is running).", json!({"pid": n("process id from list_games")}), &["pid"]),
        tool("ue_roots", "Unreal Engine games: list the starting points for paths (Player character, Player controller, Game instance, Game state, World).", json!({}), &[]),
        tool("ue_list", "Unreal: list the fields of the object/struct/array at a path, with types and current values. Path example: 'Player character.CharacterInventory.CurrentInventory[7].ChangeableData'. Arrays also accept name selectors: [Field.SubField=Value].",
            json!({"path": s("dotted path starting with a root name; arrays use [index]"), "filter": s("optional: only fields whose name contains this"), "limit": n("max lines, default 150")}), &["path"]),
        tool("ue_search", "Unreal: breadth-first search below a path for fields whose NAME contains the query (e.g. 'stamina', 'health', 'stack'). Returns full paths and current values.",
            json!({"path": s("where to start, e.g. 'Player character'"), "query": s("case-insensitive substring of field names"), "depth": n("levels to descend, default 4, max 6")}), &["path", "query"]),
        tool("ue_read", "Unreal: read the value at a path.", json!({"path": s("dotted path to a value")}), &["path"]),
        tool("ue_write", "Unreal: write a value at a path. The user must approve each write in memtamer unless they allowed writes without asking.",
            json!({"path": s("dotted path to a value"), "value": s("new value (number, or true/false for bools)")}), &["path", "value"]),
        tool("ue_add_to_table", "Unreal: add the value at a path to the user's cheat table as a restart-proof entry. For inventory-style arrays prefer a name selector instead of a slot index, e.g. 'Player character.CharacterInventory.CurrentInventory[ItemDataTable.RowName=PressureGauge].ChangeableData.CurrentStack' — the entry then follows the item when it moves slots (see ue_list output for item names).",
            json!({"path": s("dotted path to a value"), "description": s("name shown in the table")}), &["path", "description"]),
        tool("scan_first", "Value scanner (any game): start a new scan. type: Byte|2 Bytes|4 Bytes|8 Bytes|Float|Double. compare: exact|bigger|smaller|unknown.",
            json!({"type": s("value type"), "compare": s("exact|bigger|smaller|unknown"), "value": s("number (not needed for unknown)")}), &["type", "compare"]),
        tool("scan_next", "Value scanner: narrow the current scan. compare: exact|bigger|smaller|increased|decreased|changed|unchanged.",
            json!({"compare": s("comparison"), "value": s("number when compare needs one")}), &["compare"]),
        tool("scan_results", "Value scanner: show current results (address = value).", json!({"limit": n("max results, default 30")}), &[]),
        tool("read_value", "Read a value at an address or CE address expression (e.g. '2EAB5DA8' or '\"Game.exe\"+1234').",
            json!({"address": s("hex address or expression"), "type": s("value type")}), &["address", "type"]),
        tool("write_value", "Write a value at an address (needs user approval).",
            json!({"address": s("hex address or expression"), "type": s("value type"), "value": s("new value")}), &["address", "type", "value"]),
        tool("table_list", "List the user's address list / cheat table entries with live values.", json!({}), &[]),
        tool("table_add", "Add an address or pointer entry to the user's table.",
            json!({"address": s("address expression"), "offsets": json!({"type": "array", "items": {"type": "string"}, "description": "hex offsets, applied in order"}), "type": s("value type"), "description": s("name")}), &["address", "type", "description"])
    ])
}

fn call_gui(tool: &str, args: &Value) -> Result<String, String> {
    let mut s = UnixStream::connect(socket_path())
        .map_err(|_| "memtamer isn't running. Ask the user to open memtamer (and attach to their game).".to_string())?;
    writeln!(s, "{}", json!({"tool": tool, "args": args})).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "memtamer closed the connection".to_string())?;
    let text = v["text"].as_str().unwrap_or("").to_string();
    if v["ok"].as_bool() == Some(true) {
        Ok(text)
    } else {
        Err(text)
    }
}

/// stdio MCP server (JSON-RPC 2.0, one message per line).
pub fn run_bridge() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => Some(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "memtamer", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "memtamer is the user's game trainer. Only use it on single-player/co-op games without anti-cheat (memtamer enforces this). Start with `status`. For Unreal Engine games prefer ue_roots/ue_search/ue_list over raw scanning. Writes need the user's approval in the memtamer window, so tell the user when you request one."
            })),
            "ping" => Some(json!({})),
            "tools/list" => Some(json!({"tools": tool_list()})),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                let args = msg["params"]["arguments"].clone();
                let (text, is_error) = match call_gui(name, &args) {
                    Ok(t) => (t, false),
                    Err(t) => (t, true),
                };
                Some(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
            }
            _ => None,
        };
        let Some(id) = id else { continue }; // notifications get no reply
        let reply = match result {
            Some(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            None => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown method {method}")}}),
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}
