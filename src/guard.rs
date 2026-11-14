//! Anti-cheat guard. Hard rule: memtamer never touches process memory while
//! any anti-cheat is running anywhere on the system.
//!
//! - Checks use only process metadata (Linux: /proc maps, comm, cmdline;
//!   Windows: process/module lists, drivers, services) and the filesystem,
//!   never process memory, so a protected process is not touched to decide.
//! - A background watchdog sets a global LOCKDOWN flag; `mem::Process::read`
//!   and `write` refuse while it is set, so scans, freezes, the UI and any
//!   future agent/MCP access all stop at once.
//! - Fail closed: if a target can't be inspected, it is treated as protected.

use crate::platform;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

static LOCKDOWN: AtomicBool = AtomicBool::new(true); // locked until the first check passes
static REASON: Mutex<String> = Mutex::new(String::new());

/// Substrings (lowercase) of anti-cheat module/folder/process names.
const SIGS: &[(&str, &str)] = &[
    ("easyanticheat", "Easy Anti-Cheat"),
    ("start_protected_game", "Easy Anti-Cheat"),
    ("eac_launcher", "Easy Anti-Cheat"),
    ("beclient", "BattlEye"),
    ("bedaisy", "BattlEye"),
    ("beservice", "BattlEye"),
    ("battleye", "BattlEye"),
    ("xigncode", "XIGNCODE3"),
    ("gameguard", "nProtect GameGuard"),
    ("npggnt", "nProtect GameGuard"),
    ("equ8", "EQU8"),
    ("anticheatexpert", "ACE"),
    ("vanguard", "Riot Vanguard"),
    ("vgc.exe", "Riot Vanguard"),
    ("vgk.sys", "Riot Vanguard"),
    ("service:vgc", "Riot Vanguard"),
    ("service:vgk", "Riot Vanguard"),
    ("ace-base", "ACE"),
    ("anticheat-check-unavailable", "Unknown anti-cheat (memtamer couldn't list drivers/services)"),
    ("faceit", "FACEIT"),
    ("mhyprot", "mhyprot"),
    ("ricochet", "Ricochet"),
    ("javelin", "EA Javelin"),
];

fn hit(s: &str) -> Option<&'static str> {
    let s = s.to_ascii_lowercase();
    SIGS.iter().find(|(k, _)| s.contains(k)).map(|(_, v)| *v)
}

#[cfg(test)]
pub fn hit_for_test(s: &str) -> Option<&'static str> {
    hit(s)
}

pub fn locked() -> bool {
    LOCKDOWN.load(Ordering::SeqCst)
}

pub fn reason() -> String {
    REASON.lock().unwrap().clone()
}

const MODULE_RESCAN: Duration = Duration::from_secs(5);

/// pid -> when its module list was last found clean.
static CLEAN: Mutex<Option<HashMap<i32, Instant>>> = Mutex::new(None);

fn module_scan_due(pid: i32) -> bool {
    CLEAN.lock().unwrap().get_or_insert_default().get(&pid).is_none_or(|t| t.elapsed() >= MODULE_RESCAN)
}

/// Check one target process. Err(reason) means do not touch it.
pub fn check_pid(pid: i32) -> Result<(), String> {
    let paths = platform::module_paths(pid).map_err(|e| format!("can't inspect pid {pid} ({e}); refusing to be safe"))?;
    for p in &paths {
        if let Some(n) = hit(p) {
            return Err(format!("{n} is loaded in this game"));
        }
    }
    // Anti-cheat files next to the game exe (EAC/BE can load after startup).
    if let Some(exe) = platform::exe_path(pid) {
        let mut dir = PathBuf::from(&exe);
        for _ in 0..4 {
            if !dir.pop() || dir.ends_with("common") || dir.join("steamapps").exists() {
                break;
            }
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    if let Some(n) = hit(&e.file_name().to_string_lossy()) {
                        return Err(format!("{n} ships with this game"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Look at every process on the system (all users) for anti-cheat, plus
/// OS-level signals (Windows kernel drivers and services).
pub fn check_system() -> Result<(), String> {
    for s in platform::system_signals() {
        if let Some(n) = hit(&s) {
            return Err(format!("{n} is installed and active ({s})"));
        }
    }
    let procs = platform::processes();
    if procs.is_empty() {
        return Err("can't list processes; refusing to be safe".into());
    }
    {
        let live: std::collections::HashSet<i32> = procs.iter().map(|p| p.pid).collect();
        CLEAN.lock().unwrap().get_or_insert_default().retain(|pid, _| live.contains(pid));
    }
    for p in procs {
        if let Some(n) = hit(&p.name) {
            return Err(format!("{n} is running (process '{}', pid {})", p.name, p.pid));
        }
        if let Some(exe) = &p.exe {
            if let Some(n) = hit(exe) {
                return Err(format!("{n} is running ({exe}, pid {})", p.pid));
            }
            // Any Windows game with an anti-cheat module loaded locks everything,
            // not just when we're attached to that particular game.
            // Module lists are the expensive part, so a process found clean is
            // only rescanned every MODULE_RESCAN (names/services stay per-second).
            if p.mine && module_scan_due(p.pid) {
                if let Ok(paths) = platform::module_paths(p.pid) {
                    if let Some(n) = paths.iter().find_map(|m| hit(m)) {
                        return Err(format!("{n} is loaded in {exe} (pid {})", p.pid));
                    }
                    CLEAN.lock().unwrap().get_or_insert_default().insert(p.pid, Instant::now());
                }
            }
        }
    }
    Ok(())
}

/// Run a system check now and update the lockdown flag. Returns true if clear.
pub fn refresh() -> bool {
    match check_system() {
        Ok(()) => {
            LOCKDOWN.store(false, Ordering::SeqCst);
            REASON.lock().unwrap().clear();
            true
        }
        Err(r) => {
            LOCKDOWN.store(true, Ordering::SeqCst);
            *REASON.lock().unwrap() = r;
            false
        }
    }
}

/// Start the watchdog: re-checks the whole system every second.
pub fn start() {
    refresh();
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs(1));
        refresh();
    });
}
