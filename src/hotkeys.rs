//! Global hotkeys: shared types, key names and .CT virtual-key conversion.
//! The OS backend (XDG portal on Linux, RegisterHotKey on Windows) lives in
//! `platform::hotkey_thread`.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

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

/// Where the backend reports events (also wakes the UI).
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Start the hotkey thread. `wake` repaints the UI when a key fires.
pub fn start(wake: Arc<Mutex<Option<eframe::egui::Context>>>) -> Hotkeys {
    let (ctx, crx) = mpsc::channel::<Cmd>();
    let (etx, erx) = mpsc::channel::<Event>();
    let etx = Mutex::new(etx);
    let send: EventSink = Arc::new(move |e: Event| {
        let _ = etx.lock().unwrap().send(e);
        if let Some(c) = wake.lock().unwrap().as_ref() {
            c.request_repaint();
        }
    });
    std::thread::spawn(move || crate::platform::hotkey_thread(crx, send));
    Hotkeys { cmd: ctx, events: erx }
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
