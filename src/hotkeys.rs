//! Global hotkeys via the XDG GlobalShortcuts portal (KDE Plasma, GNOME 48+).
//!
//! Wayland doesn't let apps grab keys directly; instead we register named
//! shortcuts with the desktop, which shows its own confirmation dialog and
//! sends us `Activated` signals while the game has focus.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub id: String,
    pub description: String,
    /// XDG trigger syntax, e.g. "CTRL+F1".
    pub trigger: String,
}

pub enum Cmd {
    Bind(Vec<Shortcut>),
    Configure,
}

pub enum Event {
    Activated(String),
    /// id -> trigger the desktop actually assigned (may differ from requested).
    Bound(Vec<(String, String)>),
    Error(String),
}

pub struct Hotkeys {
    pub cmd: Sender<Cmd>,
    pub events: Receiver<Event>,
}

/// Start the portal thread. `wake` repaints the UI when a key fires.
pub fn start(wake: Arc<Mutex<Option<eframe::egui::Context>>>) -> Hotkeys {
    let (ctx, crx) = mpsc::channel::<Cmd>();
    let (etx, erx) = mpsc::channel::<Event>();
    std::thread::spawn(move || {
        let send = |e: Event| {
            let _ = etx.send(e);
            if let Some(c) = wake.lock().unwrap().as_ref() {
                c.request_repaint();
            }
        };
        let mut portal = match Portal::connect() {
            Ok(p) => p,
            Err(e) => {
                send(Event::Error(format!("global shortcuts unavailable: {e}")));
                return;
            }
        };
        // Signals arrive on their own thread so key presses are never blocked
        // behind a pending dialog.
        if let Ok(proxy) = Proxy::new(&portal.conn, DEST, PATH, IFACE) {
            let etx2 = etx.clone();
            let wake2 = wake.clone();
            std::thread::spawn(move || {
                let Ok(stream) = proxy.receive_signal("Activated") else { return };
                for msg in stream {
                    if let Ok((_s, id, _t, _o)) = msg.body().deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>() {
                        let _ = etx2.send(Event::Activated(id));
                        if let Some(c) = wake2.lock().unwrap().as_ref() {
                            c.request_repaint();
                        }
                    }
                }
            });
        }
        for cmd in crx {
            let r = match cmd {
                Cmd::Bind(list) => portal.bind(&list).map(Event::Bound),
                Cmd::Configure => portal.configure().map(|_| Event::Bound(vec![])),
            };
            send(r.unwrap_or_else(|e| {
                let m = e.to_string();
                Event::Error(if m.contains("UnknownMethod") || m.contains("UnknownInterface") || m.contains("No such interface") {
                    "your desktop doesn't support global shortcuts (needs KDE Plasma 5.27+, GNOME 48+, or Hyprland's portal).".into()
                } else {
                    m
                })
            }));
        }
    });
    Hotkeys { cmd: ctx, events: erx }
}

struct Portal {
    conn: Connection,
    session: Option<OwnedObjectPath>,
    counter: u32,
}

type Results = HashMap<String, OwnedValue>;

impl Portal {
    fn connect() -> zbus::Result<Self> {
        let conn = Connection::session()?;
        // Host (non-Flatpak) apps identify themselves so the desktop can show
        // "memtamer" in its dialogs and remember our shortcuts.
        if let Ok(reg) = Proxy::new(&conn, DEST, PATH, "org.freedesktop.host.portal.Registry") {
            let opts: HashMap<&str, Value> = HashMap::new();
            let _ = reg.call_method("Register", &("memtamer", opts));
        }
        Ok(Portal { conn, session: None, counter: 0 })
    }

    fn token(&mut self) -> String {
        self.counter += 1;
        format!("memtamer{}_{}", std::process::id(), self.counter)
    }

    /// Call a portal method that answers through a Request object's Response signal.
    fn request<B>(&mut self, method: &str, body: &B, token: &str) -> zbus::Result<Results>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let sender = self.conn.unique_name().map(|n| n.trim_start_matches(':').replace('.', "_")).unwrap_or_default();
        let req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
        let req = Proxy::new(&self.conn, DEST, req_path.as_str(), "org.freedesktop.portal.Request")?;
        let mut responses = req.receive_signal("Response")?; // subscribe before calling
        let proxy = Proxy::new(&self.conn, DEST, PATH, IFACE)?;
        proxy.call_method(method, body)?;
        let msg = responses.next().ok_or_else(|| zbus::Error::Failure("no portal response".into()))?;
        let (code, results): (u32, Results) = msg.body().deserialize()?;
        match code {
            0 => Ok(results),
            1 => Err(zbus::Error::Failure("cancelled in the desktop dialog".into())),
            _ => Err(zbus::Error::Failure(format!("portal error (code {code})"))),
        }
    }

    fn ensure_session(&mut self) -> zbus::Result<OwnedObjectPath> {
        if let Some(s) = &self.session {
            return Ok(s.clone());
        }
        let t = self.token();
        let st = self.token();
        let opts: HashMap<&str, Value> = HashMap::from([("handle_token", Value::from(t.as_str())), ("session_handle_token", Value::from(st.as_str()))]);
        let res = self.request("CreateSession", &(opts,), &t)?;
        let handle: String = res
            .get("session_handle")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
            .ok_or_else(|| zbus::Error::Failure("no session handle".into()))?;
        let path = OwnedObjectPath::try_from(handle).map_err(|e| zbus::Error::Failure(e.to_string()))?;
        self.session = Some(path.clone());
        Ok(path)
    }

    fn bind(&mut self, list: &[Shortcut]) -> zbus::Result<Vec<(String, String)>> {
        // A session binds once; start a fresh one so edits take effect.
        if let Some(old) = self.session.take() {
            if let Ok(s) = Proxy::new(&self.conn, DEST, old.as_str(), "org.freedesktop.portal.Session") {
                let _ = s.call_method("Close", &());
            }
        }
        let session = self.ensure_session()?;
        let shortcuts: Vec<(&str, HashMap<&str, Value>)> = list
            .iter()
            .map(|s| {
                let mut m: HashMap<&str, Value> = HashMap::new();
                m.insert("description", Value::from(s.description.as_str()));
                if !s.trigger.is_empty() {
                    m.insert("preferred_trigger", Value::from(s.trigger.as_str()));
                }
                (s.id.as_str(), m)
            })
            .collect();
        let t = self.token();
        let opts: HashMap<&str, Value> = HashMap::from([("handle_token", Value::from(t.as_str()))]);
        let res = self.request("BindShortcuts", &(&session, shortcuts, "", opts), &t)?;
        Ok(parse_bound(res.get("shortcuts")))
    }

    fn configure(&mut self) -> zbus::Result<()> {
        let session = self.ensure_session()?;
        let proxy = Proxy::new(&self.conn, DEST, PATH, IFACE)?;
        let opts: HashMap<&str, Value> = HashMap::new();
        proxy.call_method("ConfigureShortcuts", &(&session, "", opts))?;
        Ok(())
    }
}

/// results["shortcuts"] is a(sa{sv}); pull out (id, trigger_description).
fn parse_bound(v: Option<&OwnedValue>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(v) = v else { return out };
    if let Value::Array(arr) = &**v {
        for item in arr.iter() {
            if let Value::Structure(st) = item {
                let f = st.fields();
                let id = match f.first() {
                    Some(Value::Str(s)) => s.to_string(),
                    _ => continue,
                };
                let mut trig = String::new();
                if let Some(Value::Dict(d)) = f.get(1) {
                    if let Ok(Some(t)) = d.get::<&str, &str>(&"trigger_description") {
                        trig = t.to_string();
                    }
                }
                out.push((id, trig));
            }
        }
    }
    out
}

// ------------------------------------------------------------------ key names

/// Keys offered in the editor (XDG trigger names).
pub const KEYS: &[&str] = &[
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "1", "2", "3", "4", "5", "6", "7", "8",
    "9", "0", "KP_0", "KP_1", "KP_2", "KP_3", "KP_4", "KP_5", "KP_6", "KP_7", "KP_8", "KP_9", "KP_Add", "KP_Subtract",
    "KP_Multiply", "KP_Divide", "Insert", "Delete", "Home", "End", "Page_Up", "Page_Down", "a", "b", "c", "d", "e", "f",
    "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
];

/// Windows virtual-key code for a trigger key name (for .CT compatibility).
fn vk_of(key: &str) -> Option<u32> {
    let k = key.to_ascii_uppercase();
    Some(match k.as_str() {
        "CTRL" => 0x11,
        "SHIFT" => 0x10,
        "ALT" => 0x12,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGE_UP" => 0x21,
        "PAGE_DOWN" => 0x22,
        "KP_ADD" => 0x6B,
        "KP_SUBTRACT" => 0x6D,
        "KP_MULTIPLY" => 0x6A,
        "KP_DIVIDE" => 0x6F,
        _ if k.len() > 1 && k.starts_with('F') && k[1..].parse::<u32>().is_ok() => 0x6F + k[1..].parse::<u32>().ok()?,
        _ if k.starts_with("KP_") && k.len() == 4 => 0x60 + k[3..].parse::<u32>().ok()?,
        _ if k.len() == 1 => k.chars().next()? as u32, // 0-9, A-Z share ASCII codes
        _ => return None,
    })
}

fn name_of(vk: u32) -> Option<String> {
    Some(match vk {
        0x11 | 0xA2 | 0xA3 => "CTRL".into(),
        0x10 | 0xA0 | 0xA1 => "SHIFT".into(),
        0x12 | 0xA4 | 0xA5 => "ALT".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "Page_Up".into(),
        0x22 => "Page_Down".into(),
        0x6B => "KP_Add".into(),
        0x6D => "KP_Subtract".into(),
        0x6A => "KP_Multiply".into(),
        0x6F => "KP_Divide".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x60..=0x69 => format!("KP_{}", vk - 0x60),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_ascii_lowercase().to_string(),
        _ => return None,
    })
}

/// "CTRL+SHIFT+F1" -> [0x11, 0x10, 0x70]
pub fn trigger_to_vks(t: &str) -> Vec<u32> {
    t.split('+').filter_map(|k| vk_of(k.trim())).collect()
}

/// [0x11, 0x70] -> "CTRL+F1" (modifiers first, as the XDG spec expects).
pub fn vks_to_trigger(vks: &[u32]) -> Option<String> {
    let mut mods = Vec::new();
    let mut key = None;
    for &v in vks {
        let n = name_of(v)?;
        if ["CTRL", "SHIFT", "ALT"].contains(&n.as_str()) {
            if !mods.contains(&n) {
                mods.push(n);
            }
        } else {
            key = Some(n);
        }
    }
    let key = key?;
    mods.push(key);
    Some(mods.join("+"))
}
