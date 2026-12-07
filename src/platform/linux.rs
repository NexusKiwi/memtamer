//! Linux backend: games run under Proton/Wine as ordinary Linux processes.

use super::ProcInfo;
use crate::mem::Region;
use anyhow::Result;
use std::fs;
use std::io;
use std::path::PathBuf;

// ------------------------------------------------------------------ memory

/// Linux needs no handle: process_vm_* and /proc work by pid.
#[derive(Clone, Debug, Default)]
pub struct OsHandle;

pub fn inspect_handle(_pid: i32) -> OsHandle {
    OsHandle
}

pub fn open_handle(_pid: i32) -> Result<OsHandle> {
    Ok(OsHandle)
}

pub fn read_mem(pid: i32, _h: &OsHandle, addr: u64, buf: &mut [u8]) -> bool {
    let local = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: buf.len() };
    let remote = libc::iovec { iov_base: addr as *mut _, iov_len: buf.len() };
    let n = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    n >= 0 && n as usize == buf.len()
}

/// Read one u64 at each address (0 where unreadable), batched: one
/// process_vm_readv per 1024 addresses instead of one syscall each.
pub fn read_qwords(pid: i32, _h: &OsHandle, addrs: &[u64], out: &mut [u64]) {
    const BATCH: usize = 1024; // IOV_MAX
    let mut i = 0;
    while i < addrs.len() {
        let end = (i + BATCH).min(addrs.len());
        let local = libc::iovec { iov_base: out[i..end].as_mut_ptr() as *mut _, iov_len: (end - i) * 8 };
        let remote: Vec<libc::iovec> = addrs[i..end].iter().map(|&a| libc::iovec { iov_base: a as *mut _, iov_len: 8 }).collect();
        let n = unsafe { libc::process_vm_readv(pid, &local, 1, remote.as_ptr(), remote.len() as _, 0) };
        // The kernel stops at the first unreadable address: zero it, resume after.
        let done = if n < 0 { 0 } else { n as usize / 8 };
        if i + done < end {
            out[i + done] = 0;
            i += done + 1;
        } else {
            i = end;
        }
    }
}

pub fn write_mem(pid: i32, _h: &OsHandle, addr: u64, buf: &[u8]) -> Result<()> {
    let local = libc::iovec { iov_base: buf.as_ptr() as *mut _, iov_len: buf.len() };
    let remote = libc::iovec { iov_base: addr as *mut _, iov_len: buf.len() };
    let n = unsafe { libc::process_vm_writev(pid, &local, 1, &remote, 1, 0) };
    if n >= 0 && n as usize == buf.len() {
        return Ok(());
    }
    // Read-only pages (e.g. code) refuse process_vm_writev; /proc/pid/mem
    // bypasses page protection for ptrace-capable callers.
    use std::os::unix::fs::FileExt;
    let f = fs::OpenOptions::new().write(true).open(format!("/proc/{pid}/mem"))?;
    f.write_all_at(buf, addr)?;
    Ok(())
}

pub fn alive(pid: i32, _h: &OsHandle) -> bool {
    fs::metadata(format!("/proc/{pid}")).is_ok()
}

pub fn regions(pid: i32, _h: &OsHandle) -> Result<Vec<Region>> {
    let text = fs::read_to_string(format!("/proc/{pid}/maps"))?;
    let mut out = Vec::new();
    for line in text.lines() {
        // start-end perms offset dev inode path
        let mut it = line.splitn(6, ' ');
        let range = it.next().unwrap_or("");
        let perms = it.next().unwrap_or("");
        let offset = it.next().unwrap_or("0");
        let _dev = it.next();
        let _inode = it.next();
        let path = it.next().unwrap_or("").trim().to_string();
        let Some((s, e)) = range.split_once('-') else { continue };
        let (Ok(start), Ok(end)) = (u64::from_str_radix(s, 16), u64::from_str_radix(e, 16)) else {
            continue;
        };
        let pb = perms.as_bytes();
        out.push(Region {
            start,
            end,
            readable: pb.first() == Some(&b'r'),
            writable: pb.get(1) == Some(&b'w'),
            executable: pb.get(2) == Some(&b'x'),
            offset: u64::from_str_radix(offset, 16).unwrap_or(0),
            path,
        });
    }
    Ok(out)
}

/// Loaded PE modules (file name, base). Wine maps PE images as file
/// mappings, so the module base is the lowest offset-0 mapping of the file.
pub fn modules(pid: i32, h: &OsHandle) -> Vec<(String, u64)> {
    let mut seen = std::collections::BTreeMap::new();
    if let Ok(rs) = regions(pid, h) {
        for r in rs {
            let lower = r.path.to_ascii_lowercase();
            if r.offset == 0 && (lower.ends_with(".exe") || lower.ends_with(".dll")) {
                let file = r.path.rsplit('/').next().unwrap_or("").to_string();
                seen.entry(file).and_modify(|b: &mut u64| *b = (*b).min(r.start)).or_insert(r.start);
            }
        }
    }
    seen.into_iter().collect()
}

/// The Windows executable a Wine process is running, from its command line.
pub fn main_exe_name(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let arg0 = raw.split(|&b| b == 0).next()?;
    let s = String::from_utf8_lossy(arg0).replace('\\', "/");
    let file = s.rsplit('/').next()?.to_string();
    file.to_ascii_lowercase().ends_with(".exe").then_some(file)
}

/// Full Linux path of the game's exe (via its mapping), for folder checks.
pub fn exe_path(pid: i32) -> Option<String> {
    let exe = main_exe_name(pid)?;
    regions(pid, &OsHandle).ok()?.into_iter().find(|r| r.path.ends_with(&exe)).map(|r| r.path)
}

/// Allocate RWX memory in the game, within ±2 GB of `near` (for code caves).
pub fn alloc_near(pid: i32, h: &OsHandle, size: u64, near: Option<u64>) -> Result<u64> {
    inject::alloc_near(pid, &regions(pid, h)?, size, near)
}

pub fn free(pid: i32, h: &OsHandle, addr: u64, size: u64) -> Result<()> {
    inject::free(pid, &regions(pid, h)?, addr, size)
}

// ------------------------------------------------------------------ processes

pub fn processes() -> Vec<ProcInfo> {
    let uid = unsafe { libc::getuid() };
    let Ok(dir) = fs::read_dir("/proc") else { return vec![] };
    dir.flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_string_lossy().parse::<i32>().ok()?;
            use std::os::unix::fs::MetadataExt;
            let mine = e.metadata().map(|m| m.uid()).ok() == Some(uid);
            let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string();
            Some(ProcInfo { pid, name, exe: main_exe_name(pid), mine })
        })
        .collect()
}

/// Every mapped file path of a process (anti-cheat module check). Uses only
/// /proc metadata, never the process's memory.
pub fn module_paths(pid: i32) -> Result<Vec<String>> {
    Ok(regions(pid, &OsHandle)?.into_iter().map(|r| r.path).filter(|p| !p.is_empty()).collect())
}

fn env_var(pid: i32, key: &str) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    raw.split(|&b| b == 0).map(String::from_utf8_lossy).find_map(|kv| kv.strip_prefix(&prefix).map(str::to_string))
}

/// Steam passes the app id to games launched through Proton.
pub fn process_app_id(pid: i32) -> Option<u32> {
    env_var(pid, "SteamAppId").or_else(|| env_var(pid, "STEAM_COMPAT_APP_ID")).and_then(|s| s.parse().ok()).filter(|&id| id != 0)
}

/// System-wide anti-cheat signals beyond processes (none extra on Linux:
/// Proton anti-cheat runs inside game processes).
pub fn system_signals() -> Vec<String> {
    Vec::new()
}

/// Extra filter for game discovery; Linux needs none (only Wine processes
/// have a Windows exe).
pub fn game_pids() -> Option<std::collections::HashSet<i32>> {
    None
}

// ------------------------------------------------------------------ steam

pub fn steam_root() -> PathBuf {
    home().join(".local/share/Steam")
}

pub fn launch_steam(app_id: u32) -> io::Result<()> {
    std::process::Command::new("steam")
        .arg(format!("steam://rungameid/{app_id}"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

// ------------------------------------------------------------------ paths

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn config_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|_| home().join(".config")).join("memtamer")
}

pub fn state_dir() -> PathBuf {
    std::env::var("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|_| home().join(".local/state")).join("memtamer")
}

pub fn documents_dir() -> PathBuf {
    home().join("Documents")
}

pub fn runtime_dir() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => std::env::temp_dir(),
    }
}

// ------------------------------------------------------------------ ipc (agent)

pub type IpcStream = std::os::unix::net::UnixStream;

pub struct IpcServer(std::os::unix::net::UnixListener);

impl IpcServer {
    pub fn accept(&self) -> io::Result<IpcStream> {
        self.0.accept().map(|(s, _)| s)
    }
}

fn socket_path() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d).join("memtamer.sock"),
        _ => PathBuf::from(format!("/tmp/memtamer-{}.sock", unsafe { libc::getuid() })),
    }
}

pub fn ipc_name() -> String {
    socket_path().display().to_string()
}

/// Another memtamer window already serving agents?
pub fn ipc_live() -> bool {
    IpcStream::connect(socket_path()).is_ok()
}

pub fn ipc_bind() -> io::Result<IpcServer> {
    let path = socket_path();
    let _ = fs::remove_file(&path);
    let l = std::os::unix::net::UnixListener::bind(&path)?;
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)); // only this user
    Ok(IpcServer(l))
}

pub fn ipc_connect() -> io::Result<IpcStream> {
    IpcStream::connect(socket_path())
}

// ------------------------------------------------------------------ feedback

pub fn play_wav(path: PathBuf) {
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
/// Linux uses ptrace permissions (see perms.rs) instead of elevation.
pub fn is_elevated() -> bool {
    false
}

pub fn relaunch_elevated(_args: &str) -> Result<()> {
    anyhow::bail!("not needed on Linux")
}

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
        let r: zbus::Result<u32> =
            p.call("Notify", &("memtamer", LAST.load(Ordering::Relaxed), "input-keyboard", summary.as_str(), body.as_str(), actions, hints, 2000i32));
        if let Ok(id) = r {
            LAST.store(id, Ordering::Relaxed);
        }
    });
}

// ------------------------------------------------------------------ hotkeys

mod inject;
mod portal;
pub use portal::hotkey_thread;

