//! Global hotkeys via the XDG GlobalShortcuts portal (KDE Plasma, GNOME 48+).
//!
//! Wayland doesn't let apps grab keys directly; instead we register named
//! shortcuts with the desktop, which shows its own confirmation dialog and
//! sends us `Activated` signals while the game has focus.

use crate::hotkeys::{Cmd, Event, EventSink, Shortcut};
use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";

/// Runs on its own thread: applies commands, reports events through `send`.
pub fn hotkey_thread(crx: Receiver<Cmd>, send: EventSink) {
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
        let send2 = send.clone();
        std::thread::spawn(move || {
            let Ok(stream) = proxy.receive_signal("Activated") else { return };
            for msg in stream {
                if let Ok((_s, id, _t, _o)) = msg.body().deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>() {
                    send2(Event::Activated(id));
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

