//! Hotkey feedback: short generated tones (played with pw-play/paplay) and
//! optional desktop notifications.

use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub enum Cue {
    On,
    Off,
    Blip,
    Error,
}

/// (frequency Hz, duration ms) notes for each cue.
fn notes(c: Cue) -> &'static [(f32, u32)] {
    match c {
        Cue::On => &[(660.0, 70), (990.0, 110)],
        Cue::Off => &[(880.0, 70), (520.0, 110)],
        Cue::Blip => &[(780.0, 80)],
        Cue::Error => &[(180.0, 220)],
    }
}

const RATE: u32 = 44_100;

pub fn wav(c: Cue) -> Vec<u8> {
    let mut samples: Vec<i16> = Vec::new();
    for &(f, ms) in notes(c) {
        let n = RATE * ms / 1000;
        let fade = (RATE / 200) as f32; // 5 ms fade in/out avoids clicks
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let env = (i as f32 / fade).min(1.0).min((n - i) as f32 / fade);
            // A square-ish buzz for errors, sine otherwise.
            let s = if matches!(c, Cue::Error) { (2.0 * std::f32::consts::PI * f * t).sin().signum() * 0.5 } else { (2.0 * std::f32::consts::PI * f * t).sin() };
            samples.push((s * env * 0.28 * i16::MAX as f32) as i16);
        }
        samples.extend(std::iter::repeat_n(0, (RATE / 100) as usize)); // 10 ms gap
    }
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM header size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn sound_dir() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    base.join("memtamer-sounds")
}

/// Write the cue files once per run.
fn files() -> &'static Option<[PathBuf; 4]> {
    static F: OnceLock<Option<[PathBuf; 4]>> = OnceLock::new();
    F.get_or_init(|| {
        let dir = sound_dir();
        std::fs::create_dir_all(&dir).ok()?;
        let mk = |name: &str, c: Cue| -> Option<PathBuf> {
            let p = dir.join(name);
            std::fs::write(&p, wav(c)).ok()?;
            Some(p)
        };
        Some([mk("on.wav", Cue::On)?, mk("off.wav", Cue::Off)?, mk("blip.wav", Cue::Blip)?, mk("error.wav", Cue::Error)?])
    })
}

pub fn play(c: Cue) {
    let Some(f) = files() else { return };
    let path = &f[match c {
        Cue::On => 0,
        Cue::Off => 1,
        Cue::Blip => 2,
        Cue::Error => 3,
    }];
    let path = path.clone();
    // Fire and forget; reap the child on a thread so no zombies pile up.
    std::thread::spawn(move || {
        for player in ["pw-play", "paplay"] {
            if let Ok(mut child) = std::process::Command::new(player)
                .arg(&path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let _ = child.wait();
                return;
            }
        }
    });
}

/// Desktop notification via org.freedesktop.Notifications (replaces the
/// previous memtamer popup so rapid presses don't stack up).
pub fn notify(summary: String, body: String) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static LAST: AtomicU32 = AtomicU32::new(0);
    std::thread::spawn(move || {
        let Ok(conn) = zbus::blocking::Connection::session() else { return };
        let Ok(p) = zbus::blocking::Proxy::new(&conn, "org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications") else {
            return;
        };
        let hints: std::collections::HashMap<&str, zbus::zvariant::Value> =
            std::collections::HashMap::from([("transient", zbus::zvariant::Value::from(true))]);
        let actions: Vec<&str> = vec![];
        let r: zbus::Result<u32> = p.call("Notify", &("memtamer", LAST.load(Ordering::Relaxed), "input-keyboard", summary.as_str(), body.as_str(), actions, hints, 2000i32));
        if let Ok(id) = r {
            LAST.store(id, Ordering::Relaxed);
        }
    });
}
