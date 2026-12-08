//! Can we read other processes' memory? Linux restricts this with Yama
//! (kernel.yama.ptrace_scope). Fedora defaults to 0 (same user allowed);
//! Arch/CachyOS/Ubuntu default to 1 (only an app's own child processes),
//! which blocks attaching to games launched by Steam. Granting memtamer
//! CAP_SYS_PTRACE fixes scopes 1 and 2; scope 3 can't be fixed without a
//! reboot.

#[cfg(target_os = "linux")]
use std::fs;

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(windows, allow(dead_code))] // Windows only ever reports Ok
pub enum Access {
    Ok,
    /// Needs CAP_SYS_PTRACE on the binary (scope 1 or 2).
    NeedsCapability { scope: u8 },
    /// ptrace_scope 3: attaching is disabled until reboot.
    Disabled,
}

#[cfg(target_os = "linux")]
pub fn ptrace_scope() -> u8 {
    fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

#[cfg(target_os = "linux")]
/// True if this process has CAP_SYS_PTRACE (bit 19) in its effective set.
pub fn has_ptrace_cap() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("CapEff:").map(|v| u64::from_str_radix(v.trim(), 16).unwrap_or(0))))
        .is_some_and(|caps| caps & (1 << 19) != 0)
}

#[cfg(target_os = "linux")]
pub fn check() -> Access {
    decide(ptrace_scope(), has_ptrace_cap(), unsafe { libc::geteuid() } == 0)
}

/// Pure decision, separated for testing.
#[cfg(any(target_os = "linux", test))]
pub fn decide(scope: u8, has_cap: bool, root: bool) -> Access {
    let has_ptrace_cap = || has_cap;
    match scope {
        0 => Access::Ok,
        3 => Access::Disabled,
        s if has_ptrace_cap() || (s == 2 && root) || (s == 1 && root) => Access::Ok,
        s => Access::NeedsCapability { scope: s },
    }
}

pub fn explain(a: &Access) -> String {
    match a {
        Access::Ok => String::new(),
        Access::NeedsCapability { scope } => format!(
            "Your system restricts reading other programs' memory (kernel.yama.ptrace_scope = {scope}), so memtamer can't attach to games yet. \
             Click 'Grant permission' to give memtamer the ptrace capability (asks for your password once)."
        ),
        Access::Disabled => "Your system has memory access fully disabled (kernel.yama.ptrace_scope = 3). This can only be changed by setting it lower and rebooting.".into(),
    }
}

#[cfg(target_os = "linux")]
/// Run `pkexec setcap cap_sys_ptrace=eip <this exe>`. Capabilities apply on the
/// next launch, so memtamer must be restarted afterwards.
pub fn grant() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let setcap = ["/usr/sbin/setcap", "/usr/bin/setcap", "/sbin/setcap"].into_iter().find(|p| std::path::Path::new(p).exists()).unwrap_or("setcap");
    let out = std::process::Command::new("pkexec")
        .arg(setcap)
        .arg("cap_sys_ptrace=eip")
        .arg(&exe)
        .output()
        .map_err(|e| format!("couldn't run pkexec ({e}). Run manually: sudo setcap cap_sys_ptrace=eip {}", exe.display()))?;
    if out.status.success() {
        Ok(format!("Permission granted to {}. Restart memtamer to use it.", exe.display()))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(match out.status.code() {
            Some(126) | Some(127) => "Cancelled.".into(),
            _ => format!("setcap failed: {}. Manual fix: sudo setcap cap_sys_ptrace=eip {}", err.trim(), exe.display()),
        })
    }
}

#[cfg(target_os = "linux")]
/// Install a desktop menu entry pointing at this executable.
pub fn install_desktop_entry() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share/applications");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("memtamer.desktop");
    // The logo, so the launcher and (on Wayland) the taskbar show it.
    let icons = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share/icons/hicolor/256x256/apps");
    fs::create_dir_all(&icons).map_err(|e| e.to_string())?;
    fs::write(icons.join("memtamer.png"), include_bytes!("../assets/memtamer.png")).map_err(|e| e.to_string())?;
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=memtamer\nComment=Game memory scanner and cheat table loader\nExec=\"{}\"\nIcon=memtamer\nTerminal=false\nCategories=Game;\nStartupWMClass=memtamer\n",
        exe.display()
    );
    fs::write(&path, entry).map_err(|e| e.to_string())?;
    Ok(format!("Installed {}", path.display()))
}

// Windows: any process in the user's session can be opened without special
// setup (elevated games need memtamer elevated too, reported at attach).
#[cfg(windows)]
pub fn ptrace_scope() -> u8 {
    0
}

#[cfg(windows)]
pub fn has_ptrace_cap() -> bool {
    false
}

#[cfg(windows)]
pub fn check() -> Access {
    Access::Ok
}

#[cfg(windows)]
pub fn grant() -> Result<String, String> {
    Err("Not needed on Windows.".into())
}

#[cfg(windows)]
pub fn install_desktop_entry() -> Result<String, String> {
    Err("Not supported on Windows; pin memtamer.exe to Start instead.".into())
}
