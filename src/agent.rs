//! AI agent access (MCP).
//!
//! `memtamer --mcp` is a stdio MCP server that an agent (Claude Code etc.)
//! launches. It has no memory access itself: every tool call is forwarded as
//! one JSON line over a private local channel (Unix socket / named pipe) to
//! the running memtamer window,
//! which executes it on the UI thread (through the anti-cheat guard, with
//! write approval), so the user sees everything the agent does.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use crate::platform::{self, IpcStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// A tool call waiting for the UI thread.
pub struct Request {
    pub tool: String,
    pub args: Value,
    pub reply: Sender<Result<String, String>>,
}

/// GUI side: accept connections on the socket and forward requests.
/// `wake` is called so the (possibly idle) UI repaints and handles them.
pub fn start_server(wake: Arc<Mutex<Option<eframe::egui::Context>>>) -> Option<Receiver<Request>> {
    let name = platform::ipc_name();
    // A live endpoint means another memtamer window owns agent access.
    if platform::ipc_live() {
        crate::log!("agent: another memtamer instance already serves {name}");
        return None;
    }
    let listener = match platform::ipc_bind() {
        Ok(l) => l,
        Err(e) => {
            crate::log!("agent: can't bind {name}: {e}");
            return None;
        }
    };
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::spawn(move || {
        while let Ok(conn) = listener.accept() {
            let tx = tx.clone();
            let wake = wake.clone();
            std::thread::spawn(move || serve_conn(conn, tx, wake));
        }
    });
    crate::log!("agent: listening on {name}");
    Some(rx)
}

fn serve_conn(conn: IpcStream, tx: Sender<Request>, wake: Arc<Mutex<Option<eframe::egui::Context>>>) {
    // One stream for both directions (named pipes can't be cloned like sockets).
    let mut rd = BufReader::new(conn);
    loop {
        let mut line = String::new();
        match rd.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = line.trim_end();
        let reply = match serde_json::from_str::<Value>(line) {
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
        let out = rd.get_mut();
        if writeln!(out, "{msg}").and_then(|_| out.flush()).is_err() {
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
        tool("status", "memtamer status: attached game, anti-cheat guard, agent permissions, Unreal/Python/Unity reader state. Call this first.", json!({}), &[]),
        tool("list_games", "Running Proton/Wine games that memtamer can attach to.", json!({}), &[]),
        tool("attach", "Attach memtamer to a running game by pid (refused if any anti-cheat is running).", json!({"pid": n("process id from list_games")}), &["pid"]),
        tool("ue_roots", "Unreal Engine games: list the starting points for paths (Player character, Player controller, Game instance, Game state, World).", json!({}), &[]),
        tool("ue_instances", "Unreal: live objects of a class, e.g. placed buildings/containers not reachable from the player ('BP_StorageBoxConstruct_C'). If the name isn't an exact class, lists classes containing it. Use the results as path roots: '<Class>[n]' (order not stable across restarts) or, for restart-proof table entries, '<Class|sub.path>' = first instance where sub.path exists, e.g. '<BP_StorageBoxConstruct_C|Input.ItemStacks[Name=Wood]>.Input.ItemStacks[Name=Wood].Size'.",
            json!({"class": s("exact class name, or part of one to search class names")}), &["class"]),
        tool("ue_list", "Unreal: list the fields of the object/struct/array at a path, with types and current values. Path example: 'Player character.CharacterInventory.CurrentInventory[7].ChangeableData'. Arrays also accept name selectors: [Field.SubField=Value].",
            json!({"path": s("dotted path starting with a root name; arrays use [index]"), "filter": s("optional: only fields whose name contains this"), "limit": n("max lines, default 150")}), &["path"]),
        tool("ue_search", "Unreal: breadth-first search below a path for fields whose NAME contains the query (e.g. 'stamina', 'health', 'stack'). Returns full paths and current values.",
            json!({"path": s("where to start, e.g. 'Player character'"), "query": s("case-insensitive substring of field names"), "depth": n("levels to descend, default 4, max 6")}), &["path", "query"]),
        tool("ue_read", "Unreal: read the value at a path.", json!({"path": s("dotted path to a value")}), &["path"]),
        tool("ue_write", "Unreal: write a value at a path. The user must approve each write in memtamer unless they allowed writes without asking.",
            json!({"path": s("dotted path to a value"), "value": s("new value (number, or true/false for bools)")}), &["path", "value"]),
        tool("ue_add_to_table", "Unreal: add the value at a path to the user's cheat table as a restart-proof entry. For inventory-style arrays prefer a name selector instead of a slot index, e.g. 'Player character.CharacterInventory.CurrentInventory[ItemDataTable.RowName=PressureGauge].ChangeableData.CurrentStack' — the entry then follows the item when it moves slots (see ue_list output for item names).",
            json!({"path": s("dotted path to a value"), "description": s("name shown in the table")}), &["path", "description"]),
        tool("py_roots", "Embedded-Python games (e.g. Gunfire Reborn): interpreter info and the game's top-level modules. Paths start with a module name, '<ClassName>' (the live instance of that class, found by memory scan and cached; '<ClassName|Field=Value>' to pick one), or '@<hex address>'.", json!({}), &[]),
        tool("py_list", "Python: list attributes / dict entries / list items of the object at a path, with values. Example: '<CCtrlHero>.m_WieldCon.m_Item[1]'. Selectors: [Field=Value] picks the first element whose Field shows Value.",
            json!({"path": s("path"), "filter": s("optional: only names containing this (also shows methods)"), "limit": n("max lines, default 150")}), &["path"]),
        tool("py_search", "Python: breadth-first search below a path for attribute/key NAMES containing the query (e.g. 'hp', 'bullet', 'cash').",
            json!({"path": s("where to start"), "query": s("case-insensitive substring"), "depth": n("levels, default 4, max 6")}), &["path", "query"]),
        tool("py_find", "Python: live instances of a class (scans memory, a few seconds). class: name like 'CCtrlHero' or a full path. where: optional 'Field=Value' filter, e.g. 'm_Attr=HPMax'.",
            json!({"class": s("class name or path"), "where": s("optional Field=Value"), "limit": n("max results, default 30")}), &["class"]),
        tool("py_paths_to", "Python: reverse search — name paths from a module global down to the object at an address (from py_list/py_find '@...'). Slow (seconds per level); objects owned by native code may have none — then use a '<ClassName>' root instead.",
            json!({"address": s("hex address of a Python object"), "depth": n("levels up, default 6, max 10")}), &["address"]),
        tool("py_write", "Python: set an int/float/bool at a path (the attribute is re-pointed to an object holding the new value; shared numbers are never modified). Needs user approval.",
            json!({"path": s("path to a number"), "value": s("new value")}), &["path", "value"]),
        tool("py_add_to_table", "Python: add the number at a path to the user's table. The entry follows the path by name (re-resolved live; freezing re-points the attribute), so prefer '<ClassName>' roots or module globals over '@address' roots, which die with the object.",
            json!({"path": s("path to an int/float"), "description": s("name shown in the table")}), &["path", "description"]),
        tool("unity_roots", "Unity IL2CPP games (GameAssembly.dll): class count and the game's static references, which are the best path roots (e.g. 'GameRoot.Instance'). Paths start with a class name (its static fields; namespace optional), '<ClassName>' (a live instance found by a heap scan; '<ClassName|field=Value>' to pick one; may pick a stale copy, so prefer static roots) or '@<hex address>'.", json!({}), &[]),
        tool("unity_classes", "Unity: search class names (all assemblies). Shows the assembly and how many static fields each has.",
            json!({"query": s("part of a class name, e.g. 'Save', 'Player', 'Inventory'"), "limit": n("max results, default 60")}), &["query"]),
        tool("unity_list", "Unity: fields of the object/struct/class statics at a path, with types and values. Arrays and List<T> show their elements as [i]. Example: 'GameRoot.Instance._data'. Selectors: [field.path=Value] picks the first element whose field shows Value.",
            json!({"path": s("path"), "filter": s("optional: only fields whose name contains this"), "limit": n("max lines, default 150")}), &["path"]),
        tool("unity_search", "Unity: breadth-first search below a path for field NAMES containing the query (e.g. 'money', 'health', 'ammo'). Returns full paths and values.",
            json!({"path": s("where to start, e.g. 'GameRoot.Instance'"), "query": s("case-insensitive substring"), "depth": n("levels, default 4, max 6")}), &["path", "query"]),
        tool("unity_find", "Unity: live instances of a class (scans memory, a second or two). Objects the game replaced but hasn't freed yet also show up.",
            json!({"class": s("class name"), "where": s("optional field.path=Value filter"), "limit": n("max results, default 30")}), &["class"]),
        tool("unity_read", "Unity: read the value at a path.", json!({"path": s("path")}), &["path"]),
        tool("unity_write", "Unity: write a number/bool at a path (written in place). Needs user approval.",
            json!({"path": s("path to a number or bool"), "value": s("new value (bools: 1/0)")}), &["path", "value"]),
        tool("unity_add_to_table", "Unity: add the number at a path to the user's table. The entry follows the path by name (re-resolved live, so it survives the game recreating objects, rounds, restarts and updates); a Cheat Engine pointer chain is stored as a fallback.",
            json!({"path": s("path to a number"), "description": s("name shown in the table")}), &["path", "description"]),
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
        tool("table_remove", "Remove table entries whose description contains the text (case-insensitive); '*' removes all.",
            json!({"description": s("text to match, or *")}), &["description"]),
        tool("table_add", "Add an address or pointer entry to the user's table.",
            json!({"address": s("address expression"), "offsets": json!({"type": "array", "items": {"type": "string"}, "description": "hex offsets, applied in order"}), "type": s("value type"), "description": s("name")}), &["address", "type", "description"])
    ])
}

fn call_gui(tool: &str, args: &Value) -> Result<String, String> {
    let mut s = platform::ipc_connect()
        .map_err(|_| "memtamer isn't running. Ask the user to open memtamer (and attach to their game).".to_string())?;
    writeln!(s, "{}", json!({"tool": tool, "args": args})).and_then(|_| s.flush()).map_err(|e| e.to_string())?;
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
                "instructions": "memtamer is the user's game trainer. Only use it on single-player/co-op games without anti-cheat (memtamer enforces this). Start with `status`. For Unreal Engine games prefer ue_roots/ue_search/ue_list over raw scanning; for games with embedded Python (status shows a Python reader) use py_roots/py_find/py_list/py_search. For Unity IL2CPP games (status shows a Unity reader) use unity_roots/unity_classes/unity_search/unity_list and unity_add_to_table. Writes need the user's approval in the memtamer window, so tell the user when you request one."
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
