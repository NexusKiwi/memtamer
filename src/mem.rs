//! Access to another process's memory. The OS-specific calls live in
//! `platform` (process_vm_readv on Linux, ReadProcessMemory on Windows); this
//! file adds the anti-cheat gate, module cache and pointer-size detection.

use crate::platform::{self, OsHandle};
use anyhow::{bail, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type ModCache = Arc<Mutex<Option<(Instant, Vec<(String, u64)>)>>>;

#[derive(Clone, Debug)]
pub struct Region {
    pub start: u64,
    pub end: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
    pub offset: u64,
    pub path: String,
}

impl Region {
    pub fn len(&self) -> u64 {
        self.end - self.start
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtrSize {
    P32,
    P64,
}

#[derive(Clone)]
pub struct Process {
    pub pid: i32,
    pub ptr: PtrSize,
    mods: ModCache,
    os: Arc<OsHandle>,
}

impl Process {
    /// Metadata-only handle: may read /proc/<pid>/maps but never memory.
    /// Used by the anti-cheat guard before deciding whether to open.
    pub fn inspect(pid: i32) -> Self {
        Process { pid, ptr: PtrSize::P64, mods: Default::default(), os: Arc::new(platform::inspect_handle(pid)) }
    }

    /// Open a process for memory access. The anti-cheat guard runs first,
    /// before a single byte of the target's memory is read.
    pub fn open(pid: i32) -> Result<Self> {
        if !crate::guard::refresh() {
            bail!("anti-cheat lockdown: {}", crate::guard::reason());
        }
        if let Err(r) = crate::guard::check_pid(pid) {
            bail!("refusing to attach: {r}");
        }
        let mut p = Process::inspect(pid);
        p.os = Arc::new(platform::open_handle(pid)?);
        // Probe that we can actually read it.
        let regions = p.regions()?;
        let first = regions.iter().find(|r| r.readable);
        if let Some(r) = first {
            let mut b = [0u8; 1];
            if p.read(r.start, &mut b).is_err() {
                bail!("cannot read memory of pid {pid} (permission denied?)");
            }
        }
        p.ptr = p.detect_ptr_size();
        Ok(p)
    }

    /// RWX memory in the game for code caves, near `near` (±2 GB) if given.
    pub fn alloc_near(&self, size: u64, near: Option<u64>) -> Result<u64> {
        if crate::guard::locked() {
            bail!("anti-cheat lockdown: {}", crate::guard::reason());
        }
        let a = platform::alloc_near(self.pid, &self.os, size, near)?;
        crate::log!("alloc {size:#x} bytes in pid {} at {a:X} (near {near:X?})", self.pid);
        Ok(a)
    }

    pub fn free(&self, addr: u64, size: u64) -> Result<()> {
        platform::free(self.pid, &self.os, addr, size)
    }

    /// (start, end, file path) of a loaded module by file name, from the memory map.
    pub fn module_range(&self, name: &str) -> Option<(u64, u64, String)> {
        let mut out: Option<(u64, u64, String)> = None;
        for r in self.regions().ok()? {
            let file = r.path.rsplit(['/', '\\']).next().unwrap_or("");
            if !r.path.is_empty() && file.eq_ignore_ascii_case(name) {
                match &mut out {
                    Some((s, e, _)) => {
                        *s = (*s).min(r.start);
                        *e = (*e).max(r.end);
                    }
                    None => out = Some((r.start, r.end, r.path.clone())),
                }
            }
        }
        out
    }

    pub fn alive(&self) -> bool {
        platform::alive(self.pid, &self.os)
    }

    pub fn regions(&self) -> Result<Vec<Region>> {
        platform::regions(self.pid, &self.os)
    }

    pub fn read(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        if crate::guard::locked() {
            bail!("anti-cheat lockdown");
        }
        if !platform::read_mem(self.pid, &self.os, addr, buf) {
            bail!("read failed at {addr:#x}");
        }
        Ok(())
    }

    pub fn write(&self, addr: u64, buf: &[u8]) -> Result<()> {
        if crate::guard::locked() {
            bail!("anti-cheat lockdown");
        }
        platform::write_mem(self.pid, &self.os, addr, buf)
    }

    pub fn read_ptr(&self, addr: u64) -> Result<u64> {
        Ok(match self.ptr {
            PtrSize::P64 => {
                let mut b = [0u8; 8];
                self.read(addr, &mut b)?;
                u64::from_le_bytes(b)
            }
            PtrSize::P32 => {
                let mut b = [0u8; 4];
                self.read(addr, &mut b)?;
                u32::from_le_bytes(b) as u64
            }
        })
    }

    /// Base address of a loaded PE module (e.g. "Game-Win64-Shipping.exe").
    /// Wine maps PE images as file mappings, so we match on the mapped file name.
    /// Results are cached for a few seconds; misses refresh sooner so late-loaded DLLs show up.
    pub fn module_base(&self, name: &str) -> Option<u64> {
        let want = name.trim_matches('"');
        let mut g = self.mods.lock().unwrap();
        let find = |m: &[(String, u64)]| m.iter().find(|(n, _)| n.eq_ignore_ascii_case(want)).map(|(_, b)| *b);
        if let Some((t, m)) = g.as_ref() {
            let age = t.elapsed();
            if let Some(b) = find(m) {
                if age < Duration::from_secs(10) {
                    return Some(b);
                }
            } else if age < Duration::from_secs(2) {
                return None;
            }
        }
        let m = self.modules();
        let r = find(&m);
        *g = Some((Instant::now(), m));
        r
    }

    /// Loaded .exe/.dll modules as (file name, base address).
    pub fn modules(&self) -> Vec<(String, u64)> {
        platform::modules(self.pid, &self.os)
    }

    /// Detect 32- vs 64-bit game from the main executable's PE header.
    fn detect_ptr_size(&self) -> PtrSize {
        let Some(exe) = main_exe_name(self.pid) else { return PtrSize::P64 };
        let Some(base) = self.module_base(&exe) else { return PtrSize::P64 };
        let mut lfanew = [0u8; 4];
        if self.read(base + 0x3c, &mut lfanew).is_err() {
            return PtrSize::P64;
        }
        let pe = base + u32::from_le_bytes(lfanew) as u64;
        let mut hdr = [0u8; 6];
        if self.read(pe, &mut hdr).is_err() || &hdr[..4] != b"PE\0\0" {
            return PtrSize::P64;
        }
        match u16::from_le_bytes([hdr[4], hdr[5]]) {
            0x014c => PtrSize::P32,
            _ => PtrSize::P64,
        }
    }
}

pub use platform::main_exe_name;
