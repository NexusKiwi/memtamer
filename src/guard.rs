//! Anti-cheat guard. Hard rule: memtamer never touches process memory while
//! any anti-cheat is running anywhere on the system.
//!
//! - Checks use only /proc metadata (maps, comm, cmdline) and the filesystem,
//!   never process memory, so a protected process is not touched to decide.
//! - A background watchdog sets a global LOCKDOWN flag; `mem::Process::read`
//!   and `write` refuse while it is set, so scans, freezes, the UI and any
//!   future agent/MCP access all stop at once.
//! - Fail closed: if a target can't be inspected, it is treated as protected.

use crate::mem::{main_exe_name, Process};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static LOCKDOWN: AtomicBool = AtomicBool::new(true); // locked until the first check passes
static REASON: Mutex<String> = Mutex::new(String::new());

/// Substrings (lowercase) of anti-cheat module/folder/process names.
const SIGS: &[(&str, &str)] = &[
    ("easyanticheat", "Easy Anti-Cheat"),
    ("start_protected_game", "Easy Anti-Cheat"),
    ("eac_launcher", "Easy Anti-Cheat"),
    ("beclient", "BattlEye"),
    ("beservice", "BattlEye"),
    ("battleye", "BattlEye"),
    ("xigncode", "XIGNCODE3"),
    ("gameguard", "nProtect GameGuard"),
    ("npggnt", "nProtect GameGuard"),
    ("equ8", "EQU8"),
    ("anticheatexpert", "ACE"),
    ("vanguard", "Riot Vanguard"),
    ("vgc.exe", "Riot Vanguard"),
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

/// Check one target process. Err(reason) means do not touch it.
pub fn check_pid(pid: i32) -> Result<(), String> {
    let p = Process::inspect(pid);
    let regions = p.regions().map_err(|e| format!("can't inspect pid {pid} ({e}); refusing to be safe"))?;
    for r in &regions {
        if let Some(n) = hit(&r.path) {
            return Err(format!("{n} is loaded in this game"));
        }
    }
    // Anti-cheat files next to the game exe (EAC/BE can load after startup).
    if let Some(exe) = main_exe_name(pid) {
        if let Some(r) = regions.iter().find(|r| r.path.ends_with(&exe)) {
            let mut dir = PathBuf::from(&r.path);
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
    }
    Ok(())
}

/// Look at every process on the system (all users) for anti-cheat.
pub fn check_system() -> Result<(), String> {
    let dir = fs::read_dir("/proc").map_err(|e| format!("can't read /proc: {e}"))?;
    for e in dir.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if let Some(n) = hit(comm.trim()) {
            return Err(format!("{n} is running (process '{}', pid {pid})", comm.trim()));
        }
        if let Some(exe) = main_exe_name(pid) {
            if let Some(n) = hit(&exe) {
                return Err(format!("{n} is running ({exe}, pid {pid})"));
            }
            // Any Windows game with an anti-cheat module loaded locks everything,
            // not just when we're attached to that particular game.
            use std::os::unix::fs::MetadataExt;
            let mine = e.metadata().map(|m| m.uid()).ok() == Some(unsafe { libc::getuid() });
            if mine {
                if let Ok(regions) = Process::inspect(pid).regions() {
                    if let Some(n) = regions.iter().find_map(|r| hit(&r.path)) {
                        return Err(format!("{n} is loaded in {exe} (pid {pid})"));
                    }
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
