//! Operating-system layer. Everything that differs between Linux (games under
//! Proton/Wine) and Windows (native games) lives behind these functions; the
//! rest of memtamer (scanner, tables, pointer scan, Unreal reader, UI) only
//! uses them through `mem::Process`, `guard`, `games`, `hotkeys`, `sound`
//! and `agent`.
//!
//! Each backend provides:
//! - memory:   OsHandle, open_handle, inspect_handle, read_mem, write_mem,
//!             alive, regions, modules, main_exe_name, exe_path,
//!             alloc_near, free (code caves for Auto Assembler scripts)
//! - processes: processes(), module_paths(), process_app_id(), game_pids(),
//!             system_signals() (drivers/services for the anti-cheat guard)
//! - steam:    steam_root(), launch_steam()
//! - paths:    config_dir(), state_dir(), documents_dir(), runtime_dir()
//! - ipc:      IpcServer, IpcStream, ipc_bind(), ipc_connect(), ipc_live()
//! - feedback: play_wav(), notify()
//! - hotkeys:  hotkey_thread()

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// One running process, as seen by the anti-cheat guard and game discovery.
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub pid: i32,
    /// Short process name (Linux: comm; Windows: exe file name).
    pub name: String,
    /// The Windows executable it runs (Wine processes on Linux, every process on Windows).
    pub exe: Option<String>,
    /// Owned by the current user (we can inspect it).
    pub mine: bool,
}
