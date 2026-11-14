//! Plain-text session log at ~/.local/state/memtamer/memtamer.log
//! (previous session kept as memtamer.log.1).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

pub fn path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".local/state/memtamer/memtamer.log")
}

pub fn init() {
    let p = path();
    let _ = fs::create_dir_all(p.parent().unwrap());
    let _ = fs::rename(&p, p.with_extension("log.1"));
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = LOG.set(Mutex::new(f));
    }
    START.get_or_init(Instant::now);
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    write(&format!("memtamer {} started (unix time {unix})", env!("CARGO_PKG_VERSION")));
}

pub fn write(msg: &str) {
    let t = START.get().map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0);
    match LOG.get() {
        Some(m) => {
            if let Ok(mut f) = m.lock() {
                let _ = writeln!(f, "[{t:9.3}] {msg}");
            }
        }
        None => eprintln!("[{t:9.3}] {msg}"),
    }
}

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { $crate::log::write(&format!($($a)*)) };
}
