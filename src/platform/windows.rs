//! Windows backend: native games through the Win32 API.
//!
//! Memory goes through ReadProcessMemory/WriteProcessMemory on a process
//! handle; process and module lists come from Toolhelp32 snapshots; the
//! anti-cheat guard also sees loaded kernel drivers and running services.

use super::ProcInfo;
use crate::hotkeys::{Cmd, Event, EventSink};
use crate::mem::Region;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::ffi::{OsStr, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, TryRecvError};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_FILENAME, SND_NODEFAULT, SND_SYNC};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Diagnostics::Debug::{FlushInstructionCache, ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

unsafe fn from_pwstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// Owned Win32 handle, closed on drop.
struct Handle(HANDLE);

impl Handle {
    fn valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.valid() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

// ------------------------------------------------------------------ memory

/// A process handle. `inspect_handle` only has query rights (never memory);
/// `open_handle` adds read/write/operation rights.
pub struct OsHandle(Handle);

// A process handle is a kernel object reference; usable from any thread.
unsafe impl Send for OsHandle {}
unsafe impl Sync for OsHandle {}

impl Default for OsHandle {
    fn default() -> Self {
        OsHandle(Handle(null_mut()))
    }
}

impl std::fmt::Debug for OsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "OsHandle({:p})", self.0.0)
    }
}

fn open_process(pid: i32, access: PROCESS_ACCESS_RIGHTS) -> Handle {
    Handle(unsafe { OpenProcess(access, FALSE, pid as u32) })
}

pub fn inspect_handle(pid: i32) -> OsHandle {
    OsHandle(open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION))
}

pub fn open_handle(pid: i32) -> Result<OsHandle> {
    let h = open_process(pid, PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_QUERY_INFORMATION);
    if !h.valid() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            bail!("access denied opening pid {pid} (if the game runs as administrator, run memtamer as administrator too)");
        }
        bail!("can't open pid {pid}: {e}");
    }
    Ok(OsHandle(h))
}

pub fn read_mem(_pid: i32, h: &OsHandle, addr: u64, buf: &mut [u8]) -> bool {
    if !h.0.valid() || buf.is_empty() {
        return buf.is_empty();
    }
    let mut n = 0usize;
    let ok = unsafe { ReadProcessMemory(h.0.0, addr as *const c_void, buf.as_mut_ptr() as *mut c_void, buf.len(), &mut n) };
    ok != 0 && n == buf.len()
}

/// Read one u64 at each address (0 where unreadable).
pub fn read_qwords(pid: i32, h: &OsHandle, addrs: &[u64], out: &mut [u64]) {
    for (a, o) in addrs.iter().zip(out.iter_mut()) {
        let mut b = [0u8; 8];
        *o = if read_mem(pid, h, *a, &mut b) { u64::from_le_bytes(b) } else { 0 };
    }
}

pub fn write_mem(pid: i32, h: &OsHandle, addr: u64, buf: &[u8]) -> Result<()> {
    if !h.0.valid() {
        bail!("pid {pid} is not open for writing");
    }
    let write = || {
        let mut n = 0usize;
        let ok = unsafe { WriteProcessMemory(h.0.0, addr as *const c_void, buf.as_ptr() as *const c_void, buf.len(), &mut n) };
        ok != 0 && n == buf.len()
    };
    if write() {
        return Ok(());
    }
    // Read-only pages (e.g. code): lift the protection for the write, then restore it.
    let mut old = 0u32;
    if unsafe { VirtualProtectEx(h.0.0, addr as *const c_void, buf.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        bail!("write to {addr:#X} failed: {}", io::Error::last_os_error());
    }
    let ok = write();
    let err = io::Error::last_os_error();
    let mut tmp = 0u32;
    unsafe {
        VirtualProtectEx(h.0.0, addr as *const c_void, buf.len(), old, &mut tmp);
        FlushInstructionCache(h.0.0, addr as *const c_void, buf.len());
    }
    if !ok {
        bail!("write to {addr:#X} failed: {err}");
    }
    Ok(())
}

pub fn alive(pid: i32, h: &OsHandle) -> bool {
    let tmp;
    let handle = if h.0.valid() {
        h.0.0
    } else {
        tmp = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION);
        if !tmp.valid() {
            return false;
        }
        tmp.0
    };
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32 }
}

struct Module {
    name: String,
    path: String,
    base: u64,
}

/// Loaded modules via a Toolhelp32 snapshot (the kernel reads the loader
/// list; we never read the target's memory for this).
fn module_list(pid: i32) -> io::Result<Vec<Module>> {
    let mut snap = Handle(INVALID_HANDLE_VALUE);
    for _ in 0..5 {
        snap = Handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid as u32) });
        // ERROR_BAD_LENGTH: the module list changed mid-snapshot; retry.
        if snap.valid() || unsafe { GetLastError() } != ERROR_BAD_LENGTH {
            break;
        }
    }
    if !snap.valid() {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    let mut e: MODULEENTRY32W = unsafe { zeroed() };
    e.dwSize = size_of::<MODULEENTRY32W>() as u32;
    let mut ok = unsafe { Module32FirstW(snap.0, &mut e) };
    while ok != 0 {
        out.push(Module { name: from_wide(&e.szModule), path: from_wide(&e.szExePath), base: e.modBaseAddr as u64 });
        ok = unsafe { Module32NextW(snap.0, &mut e) };
    }
    Ok(out)
}

pub fn regions(pid: i32, h: &OsHandle) -> Result<Vec<Region>> {
    if !h.0.valid() {
        bail!("pid {pid} is not open");
    }
    let mods = module_list(pid).unwrap_or_default();
    let mut out = Vec::new();
    let mut addr = 0u64;
    loop {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
        let n = unsafe { VirtualQueryEx(h.0.0, addr as *const c_void, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if n == 0 {
            break;
        }
        let start = mbi.BaseAddress as u64;
        let end = start.saturating_add(mbi.RegionSize as u64);
        if mbi.State == MEM_COMMIT {
            let p = mbi.Protect & 0xFF;
            let guard = mbi.Protect & PAGE_GUARD != 0;
            let readable = !guard && p != PAGE_NOACCESS && p != 0;
            let writable = matches!(p, PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY);
            let executable = matches!(p, PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY);
            let alloc = mbi.AllocationBase as u64;
            let (path, offset) = match mods.iter().find(|m| mbi.Type == MEM_IMAGE && m.base == alloc) {
                Some(m) => (m.path.clone(), start - alloc),
                None => (String::new(), 0),
            };
            out.push(Region { start, end, readable, writable, executable, offset, path });
        }
        if end <= addr {
            break;
        }
        addr = end;
    }
    if out.is_empty() {
        bail!("can't query memory of pid {pid}: {}", io::Error::last_os_error());
    }
    Ok(out)
}

/// Allocate RWX memory in the game, within ±2 GB of `near` if given.
pub fn alloc_near(pid: i32, h: &OsHandle, size: u64, near: Option<u64>) -> Result<u64> {
    if !h.0.valid() {
        bail!("pid {pid} is not open");
    }
    let try_at = |addr: u64| -> Option<u64> {
        let p = unsafe { VirtualAllocEx(h.0.0, addr as *const c_void, size as usize, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) };
        (!p.is_null()).then_some(p as u64)
    };
    let Some(near) = near else {
        return try_at(0).ok_or_else(|| anyhow::anyhow!("VirtualAllocEx failed: {}", io::Error::last_os_error()));
    };
    const LIMIT: u64 = 0x7FF0_0000;
    const GRAN: u64 = 0x10000;
    let lo = near.saturating_sub(LIMIT).max(GRAN);
    let hi = near + LIMIT;
    // Free blocks in range, closest to `near` first.
    let mut cands = Vec::new();
    let mut addr = lo;
    while addr < hi {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
        if unsafe { VirtualQueryEx(h.0.0, addr as *const c_void, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let s = mbi.BaseAddress as u64;
        let e = s + mbi.RegionSize as u64;
        if mbi.State == MEM_FREE {
            let s2 = (s + GRAN - 1) & !(GRAN - 1);
            if e >= s2 + size {
                let max = (e - size) & !(GRAN - 1);
                cands.push((near & !(GRAN - 1)).clamp(s2, max.max(s2)));
            }
        }
        if e <= addr {
            break;
        }
        addr = e;
    }
    cands.sort_by_key(|a| a.abs_diff(near));
    for a in cands.into_iter().take(32) {
        if let Some(p) = try_at(a) {
            return Ok(p);
        }
    }
    bail!("no free memory within 2 GB of {near:#X}")
}

pub fn free(_pid: i32, h: &OsHandle, addr: u64, _size: u64) -> Result<()> {
    if unsafe { VirtualFreeEx(h.0.0, addr as *mut c_void, 0, MEM_RELEASE) } == 0 {
        bail!("VirtualFreeEx: {}", io::Error::last_os_error());
    }
    Ok(())
}

/// Loaded modules (file name, base), sorted by name.
pub fn modules(pid: i32, _h: &OsHandle) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = module_list(pid).unwrap_or_default().into_iter().map(|m| (m.name, m.base)).collect();
    v.sort();
    v
}

/// Full path of a process's executable (query rights only).
pub fn exe_path(pid: i32) -> Option<String> {
    let h = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION);
    if !h.valid() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// The executable file name of a process.
pub fn main_exe_name(pid: i32) -> Option<String> {
    let p = exe_path(pid)?;
    Some(p.rsplit(['\\', '/']).next()?.to_string())
}

// ------------------------------------------------------------------ processes

fn session_of(pid: u32) -> Option<u32> {
    let mut s = 0u32;
    (unsafe { ProcessIdToSessionId(pid, &mut s) } != 0).then_some(s)
}

pub fn processes() -> Vec<ProcInfo> {
    let snap = Handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) });
    if !snap.valid() {
        return vec![];
    }
    let me = session_of(unsafe { GetCurrentProcessId() });
    let mut out = Vec::new();
    let mut e: PROCESSENTRY32W = unsafe { zeroed() };
    e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut ok = unsafe { Process32FirstW(snap.0, &mut e) };
    while ok != 0 {
        let pid = e.th32ProcessID;
        let name = from_wide(&e.szExeFile);
        // "Mine" = in this desktop session (system services live in session 0).
        let mine = pid > 4 && me.is_some() && session_of(pid) == me;
        out.push(ProcInfo { pid: pid as i32, exe: Some(name.clone()), name, mine });
        ok = unsafe { Process32NextW(snap.0, &mut e) };
    }
    out
}

/// Every loaded module path of a process (anti-cheat module check).
pub fn module_paths(pid: i32) -> Result<Vec<String>> {
    Ok(module_list(pid)?.into_iter().map(|m| m.path).collect())
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
    let set = unsafe { &mut *(lparam as *mut HashSet<i32>) };
    unsafe {
        if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            set.insert(pid as i32);
        }
    }
    TRUE
}

/// Pids that could be games: they own a visible top-level window and don't
/// run from the Windows folder. (Linux: None — the Wine .exe check suffices.)
pub fn game_pids() -> Option<HashSet<i32>> {
    let mut set = HashSet::new();
    unsafe { EnumWindows(Some(collect_window), &mut set as *mut _ as LPARAM) };
    set.remove(&(unsafe { GetCurrentProcessId() } as i32));
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_ascii_lowercase();
    set.retain(|&pid| exe_path(pid).is_some_and(|p| !p.to_ascii_lowercase().starts_with(&windir)));
    Some(set)
}

/// Steam app id of a running game: the installed Steam game whose folder
/// holds its exe (Windows doesn't let us read another process's environment
/// without reading its memory).
pub fn process_app_id(pid: i32) -> Option<u32> {
    let exe = exe_path(pid)?.to_ascii_lowercase().replace('/', "\\");
    crate::games::installed_games().into_iter().find_map(|g| {
        let dir = g.install_dir.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
        let dir = dir.trim_end_matches('\\').to_string() + "\\";
        exe.starts_with(&dir).then_some(g.app_id)
    })
}

/// Running services and kernel-driver services ("service:Name"). Kernel
/// anti-cheats (EAC, BattlEye, Vanguard, FACEIT...) are always driver
/// services, so they show up here even when their user-mode parts hide from
/// process inspection. (EnumDeviceDrivers + GetDeviceDriverBaseNameW was
/// dropped: quadratic, ~50 ms per check.) Fail closed: if the list can't be
/// read, a sentinel the guard treats as anti-cheat is returned.
pub fn system_signals() -> Vec<String> {
    let mut out = Vec::new();
    // Services and driver services that are currently running.
    match running_services() {
        Some(list) => out.extend(list.into_iter().map(|s| format!("service:{s}"))),
        None => out.push("anticheat-check-unavailable (services)".into()),
    }
    out
}

fn running_services() -> Option<Vec<String>> {
    struct Scm(SC_HANDLE);
    impl Drop for Scm {
        fn drop(&mut self) {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
    let scm = Scm(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE) });
    if scm.0.is_null() {
        return None;
    }
    let mut out = Vec::new();
    let mut resume = 0u32;
    let mut buf = vec![0u64; 32 * 1024]; // 256 KiB, 8-byte aligned
    loop {
        let (mut needed, mut count) = (0u32, 0u32);
        let ok = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32 | SERVICE_DRIVER,
                SERVICE_ACTIVE,
                buf.as_mut_ptr() as *mut u8,
                (buf.len() * 8) as u32,
                &mut needed,
                &mut count,
                &mut resume,
                null(),
            )
        };
        let more = ok == 0 && unsafe { GetLastError() } == ERROR_MORE_DATA;
        if ok == 0 && !more {
            return None;
        }
        let items = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize) };
        for s in items {
            out.push(unsafe { from_pwstr(s.lpServiceName) });
        }
        if !more {
            break;
        }
        if count == 0 {
            buf.resize((needed as usize).div_ceil(8) + 1024, 0);
        }
    }
    Some(out)
}

// ------------------------------------------------------------------ steam

fn reg_string(subkey: &str, value: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, wide(subkey).as_ptr(), wide(value).as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr() as *mut c_void, &mut size)
    };
    (r == ERROR_SUCCESS).then(|| from_wide(&buf))
}

pub fn steam_root() -> PathBuf {
    reg_string(r"Software\Valve\Steam", "SteamPath")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)\Steam"))
}

pub fn launch_steam(app_id: u32) -> io::Result<()> {
    let url = wide(format!("steam://rungameid/{app_id}"));
    let r = unsafe { ShellExecuteW(null_mut(), wide("open").as_ptr(), url.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if r as usize > 32 { Ok(()) } else { Err(io::Error::other("couldn't open the steam:// link (is Steam installed?)")) }
}

// ------------------------------------------------------------------ paths

fn env_dir(var: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn config_dir() -> PathBuf {
    env_dir("APPDATA").join("memtamer")
}

pub fn state_dir() -> PathBuf {
    env_dir("LOCALAPPDATA").join("memtamer")
}

/// The real Documents folder (often redirected into OneDrive on Windows 11).
pub fn documents_dir() -> PathBuf {
    let mut p: windows_sys::core::PWSTR = null_mut();
    let r = unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, 0, null_mut(), &mut p) };
    let s = if r == 0 { unsafe { from_pwstr(p) } } else { String::new() };
    unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(p as *const c_void) };
    if s.is_empty() { env_dir("USERPROFILE").join("Documents") } else { PathBuf::from(s) }
}

pub fn runtime_dir() -> PathBuf {
    std::env::temp_dir()
}

// ------------------------------------------------------------------ ipc (agent)

/// A connected named-pipe end. `File` does synchronous Read/Write on pipes.
pub type IpcStream = std::fs::File;

pub struct IpcServer {
    /// The first pipe instance, created by `ipc_bind` to claim the name.
    first: Mutex<Option<isize>>,
}

pub fn ipc_name() -> String {
    let user: String = std::env::var("USERNAME").unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    format!(r"\\.\pipe\memtamer-{user}")
}

fn create_pipe(first: bool) -> io::Result<HANDLE> {
    let flags = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let h = unsafe {
        CreateNamedPipeW(
            wide(ipc_name()).as_ptr(),
            flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            null(),
        )
    };
    if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(h) }
}

impl IpcServer {
    pub fn accept(&self) -> io::Result<IpcStream> {
        loop {
            let pending = self.first.lock().unwrap().take();
            let h = match pending {
                Some(h) => h as HANDLE,
                None => create_pipe(false)?,
            };
            let ok = unsafe { ConnectNamedPipe(h, null_mut()) } != 0;
            let err = unsafe { GetLastError() };
            // PIPE_CONNECTED: client arrived before we waited. NO_DATA: it
            // already left; hand it over anyway, the reader just sees EOF.
            if ok || err == ERROR_PIPE_CONNECTED || err == ERROR_NO_DATA {
                return Ok(unsafe { std::fs::File::from_raw_handle(h as _) });
            }
            unsafe { CloseHandle(h) };
        }
    }
}

/// Another memtamer window already serving agents?
pub fn ipc_live() -> bool {
    ipc_connect().is_ok()
}

pub fn ipc_bind() -> io::Result<IpcServer> {
    // FIRST_PIPE_INSTANCE fails if someone else (another memtamer, or a
    // squatter) already owns the name.
    let h = create_pipe(true)?;
    Ok(IpcServer { first: Mutex::new(Some(h as isize)) })
}

pub fn ipc_connect() -> io::Result<IpcStream> {
    let name = ipc_name();
    for _ in 0..3 {
        match std::fs::OpenOptions::new().read(true).write(true).open(&name) {
            Ok(f) => return Ok(f),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                unsafe { WaitNamedPipeW(wide(&name).as_ptr(), 2000) };
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("memtamer pipe busy"))
}

// ------------------------------------------------------------------ feedback

pub fn play_wav(path: PathBuf) {
    std::thread::spawn(move || {
        let w = wide(&path);
        unsafe { PlaySoundW(w.as_ptr(), null_mut(), SND_FILENAME | SND_NODEFAULT | SND_SYNC) };
    });
}

/// No desktop toast on Windows yet (needs an installed app identity);
/// hotkeys still give sound cues.
/// Short desktop notification (hotkey feedback). Uses a tray-icon balloon,
/// which Windows 10/11 shows as a toast. The tray icon is removed again a
/// few seconds after the last notification.
pub fn notify(summary: String, body: String) {
    use std::sync::OnceLock;
    use std::sync::mpsc::{Sender, channel};
    static TX: OnceLock<Mutex<Sender<(String, String)>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel::<(String, String)>();
        std::thread::spawn(move || notifier_thread(rx));
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send((summary, body));
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn notifier_thread(rx: Receiver<(String, String)>) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{NIF_ICON, NIF_INFO, NIF_REALTIME, NIF_TIP, NIIF_NOSOUND, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
    unsafe {
        // A message-only window to own the tray icon.
        let class = wide("STATIC");
        let hwnd = CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), null_mut(), null());
        if hwnd.is_null() {
            return;
        }
        let hinst = GetModuleHandleW(null());
        // Resource id 1 = the app icon from assets/memtamer.rc.
        let small = GetSystemMetrics(SM_CXSMICON);
        let icon = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, small, small, 0) as HICON;
        let big = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, 64, 64, 0) as HICON;
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.hIcon = icon;
        nid.hBalloonIcon = big;
        copy_wide(&mut nid.szTip, "memtamer");
        let mut shown = false;
        loop {
            match rx.recv_timeout(Duration::from_secs(8)) {
                Ok((title, body)) => {
                    nid.uFlags = NIF_ICON | NIF_TIP | NIF_INFO | NIF_REALTIME;
                    copy_wide(&mut nid.szInfoTitle, &title);
                    copy_wide(&mut nid.szInfo, if body.is_empty() { " " } else { &body });
                    // Our own sound cue plays separately; keep the balloon silent.
                    nid.dwInfoFlags = NIIF_NOSOUND | if big.is_null() { 0 } else { NIIF_USER };
                    let op = if shown { NIM_MODIFY } else { NIM_ADD };
                    shown = Shell_NotifyIconW(op, &nid) != 0 || shown;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if shown {
                        Shell_NotifyIconW(NIM_DELETE, &nid);
                        shown = false;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if shown {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

// ------------------------------------------------------------------ elevation

/// True when memtamer runs as administrator (elevated token).
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    unsafe {
        let mut tok: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut el: TOKEN_ELEVATION = zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(tok, TokenElevation, &mut el as *mut _ as *mut c_void, size_of::<TOKEN_ELEVATION>() as u32, &mut len) != 0;
        CloseHandle(tok);
        ok && el.TokenIsElevated != 0
    }
}

/// Start a new elevated copy of memtamer with `args` (shows the UAC prompt).
/// The caller should exit once this returns Ok.
pub fn relaunch_elevated(args: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let (verb, file, params) = (wide("runas"), wide(&exe), wide(args));
    let r = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), null(), SW_SHOWNORMAL) } as isize;
    if r <= 32 {
        bail!(if r == ERROR_CANCELLED as isize || r == 5 { "the administrator prompt was cancelled".to_string() } else { format!("couldn't restart as administrator (code {r})") });
    }
    Ok(())
}

// ------------------------------------------------------------------ hotkeys

/// Global hotkeys via RegisterHotKey. Runs on its own thread, which owns the
/// registrations and receives WM_HOTKEY in its message queue.
pub fn hotkey_thread(crx: Receiver<Cmd>, send: EventSink) {
    let mut ids: Vec<String> = Vec::new(); // hotkey id n = ids[n - 1]
    let unregister_all = |ids: &mut Vec<String>| {
        for n in 1..=ids.len() {
            unsafe { UnregisterHotKey(null_mut(), n as i32) };
        }
        ids.clear();
    };
    let mut msg: MSG = unsafe { zeroed() };
    // Make sure this thread has a message queue before registering.
    unsafe { PeekMessageW(&mut msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE) };
    loop {
        loop {
            match crx.try_recv() {
                Ok(Cmd::Bind(list)) => {
                    unregister_all(&mut ids);
                    let mut bound = Vec::new();
                    let mut failed = Vec::new();
                    for s in list {
                        let mut mods = MOD_NOREPEAT;
                        let mut key = None;
                        for vk in crate::hotkeys::trigger_to_vks(&s.trigger) {
                            match vk {
                                0x11 => mods |= MOD_CONTROL,
                                0x10 => mods |= MOD_SHIFT,
                                0x12 => mods |= MOD_ALT,
                                k => key = Some(k),
                            }
                        }
                        let ok = key.is_some_and(|k| unsafe { RegisterHotKey(null_mut(), ids.len() as i32 + 1, mods, k) } != 0);
                        if ok {
                            ids.push(s.id.clone());
                            bound.push((s.id, s.trigger));
                        } else {
                            failed.push(s.trigger);
                        }
                    }
                    send(Event::Bound(bound));
                    if !failed.is_empty() {
                        send(Event::Error(format!("couldn't register {} — the key is invalid or another program already uses it.", failed.join(", "))));
                    }
                }
                Ok(Cmd::Configure) => {
                    send(Event::Error("on Windows, pick hotkeys directly in memtamer's hotkey editor.".into()));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    unregister_all(&mut ids);
                    return;
                }
            }
        }
        while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_HOTKEY {
                if let Some(id) = (msg.wParam as usize).checked_sub(1).and_then(|i| ids.get(i)) {
                    send(Event::Activated(id.clone()));
                }
            }
        }
        // Wake on a hotkey message, or every 50 ms to pick up commands.
        unsafe { MsgWaitForMultipleObjects(0, null(), FALSE, 50, QS_ALLINPUT) };
    }
}
