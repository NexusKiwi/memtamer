//! Finding running Proton games, installed Steam games, and anti-cheat.

use crate::mem::main_exe_name;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct GameProc {
    pub pid: i32,
    pub exe: String,
    pub app_id: Option<u32>,
}

/// Executables that are part of Wine/Proton/Steam plumbing, never the game.
const NOISE: &[&str] = &[
    "steam.exe", "services.exe", "winedevice.exe", "plugplay.exe", "svchost.exe",
    "explorer.exe", "rpcss.exe", "tabtip.exe", "wineboot.exe", "winemenubuilder.exe",
    "conhost.exe", "start.exe", "rundll32.exe", "crashreportclient.exe", "unitycrashhandler64.exe",
    "steamwebhelper.exe", "unrealcefsubprocess.exe", "easyanticheat.exe", "easyanticheat_eos.exe",
    "beservice.exe", "beservice_x64.exe",
];

fn env_var(pid: i32, key: &str) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    raw.split(|&b| b == 0)
        .map(String::from_utf8_lossy)
        .find_map(|kv| kv.strip_prefix(&prefix).map(str::to_string))
}

pub fn running_games() -> Vec<GameProc> {
    let uid = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc") else { return out };
    for e in dir.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        use std::os::unix::fs::MetadataExt;
        if e.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Some(exe) = main_exe_name(pid) else { continue };
        if NOISE.contains(&exe.to_ascii_lowercase().as_str()) {
            continue;
        }
        let app_id = env_var(pid, "SteamAppId")
            .or_else(|| env_var(pid, "STEAM_COMPAT_APP_ID"))
            .and_then(|s| s.parse().ok())
            .filter(|&id| id != 0);
        out.push(GameProc { pid, exe, app_id });
    }
    // Unreal games spawn a launcher stub plus the real "-Shipping" binary; show the real one first.
    out.sort_by_key(|g| (!g.exe.to_ascii_lowercase().contains("shipping"), g.pid));
    out
}

#[derive(Clone, Debug)]
pub struct SteamGame {
    pub app_id: u32,
    pub name: String,
    pub install_dir: PathBuf,
}

fn steam_root() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".local/share/Steam")
}

fn vdf_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    text.lines().find_map(|l| {
        let l = l.trim();
        let rest = l.strip_prefix(&pat)?.trim();
        Some(rest.trim_matches('"'))
    })
}

pub fn installed_games() -> Vec<SteamGame> {
    let root = steam_root();
    let mut libs = vec![root.join("steamapps")];
    if let Ok(t) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
        for l in t.lines() {
            let l = l.trim();
            if let Some(rest) = l.strip_prefix("\"path\"") {
                let p = PathBuf::from(rest.trim().trim_matches('"')).join("steamapps");
                if !libs.contains(&p) {
                    libs.push(p);
                }
            }
        }
    }
    let mut out = Vec::new();
    for lib in libs {
        let Ok(dir) = fs::read_dir(&lib) else { continue };
        for e in dir.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if !(n.starts_with("appmanifest_") && n.ends_with(".acf")) {
                continue;
            }
            let Ok(t) = fs::read_to_string(e.path()) else { continue };
            let (Some(id), Some(name), Some(dir)) =
                (vdf_value(&t, "appid"), vdf_value(&t, "name"), vdf_value(&t, "installdir"))
            else {
                continue;
            };
            let Ok(app_id) = id.parse() else { continue };
            // Skip Proton, runtimes and redistributables.
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("proton") || lower.contains("steam linux runtime") || lower.contains("steamworks common") {
                continue;
            }
            out.push(SteamGame { app_id, name: name.to_string(), install_dir: lib.join("common").join(dir) });
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

pub fn launch(app_id: u32) -> std::io::Result<()> {
    std::process::Command::new("steam")
        .arg(format!("steam://rungameid/{app_id}"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}
