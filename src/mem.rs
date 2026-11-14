//! Raw access to another process's memory via process_vm_readv/writev.
//! Works for any process owned by the same user while kernel.yama.ptrace_scope = 0.

use anyhow::{bail, Result};
use std::fs;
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
}

impl Process {
    /// Metadata-only handle: may read /proc/<pid>/maps but never memory.
    /// Used by the anti-cheat guard before deciding whether to open.
    pub fn inspect(pid: i32) -> Self {
        Process { pid, ptr: PtrSize::P64, mods: Default::default() }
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

    pub fn alive(&self) -> bool {
        fs::metadata(format!("/proc/{}", self.pid)).is_ok()
    }

    pub fn regions(&self) -> Result<Vec<Region>> {
        let text = fs::read_to_string(format!("/proc/{}/maps", self.pid))?;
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

    pub fn read(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        if crate::guard::locked() {
            bail!("anti-cheat lockdown");
        }
        let local = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: buf.len() };
        let remote = libc::iovec { iov_base: addr as *mut _, iov_len: buf.len() };
        let n = unsafe { libc::process_vm_readv(self.pid, &local, 1, &remote, 1, 0) };
        if n < 0 || n as usize != buf.len() {
            bail!("read failed at {addr:#x}");
        }
        Ok(())
    }

    pub fn write(&self, addr: u64, buf: &[u8]) -> Result<()> {
        if crate::guard::locked() {
            bail!("anti-cheat lockdown");
        }
        let local = libc::iovec { iov_base: buf.as_ptr() as *mut _, iov_len: buf.len() };
        let remote = libc::iovec { iov_base: addr as *mut _, iov_len: buf.len() };
        let n = unsafe { libc::process_vm_writev(self.pid, &local, 1, &remote, 1, 0) };
        if n >= 0 && n as usize == buf.len() {
            return Ok(());
        }
        // Read-only pages (e.g. code) refuse process_vm_writev; /proc/pid/mem
        // bypasses page protection for ptrace-capable callers.
        use std::os::unix::fs::FileExt;
        let f = fs::OpenOptions::new().write(true).open(format!("/proc/{}/mem", self.pid))?;
        f.write_all_at(buf, addr)?;
        Ok(())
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

    /// Path-suffixes of all mapped .exe/.dll files, for UI and anti-cheat checks.
    pub fn modules(&self) -> Vec<(String, u64)> {
        let mut seen = std::collections::BTreeMap::new();
        if let Ok(rs) = self.regions() {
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

/// The Windows executable a wine process is running, taken from its cmdline.
pub fn main_exe_name(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let arg0 = raw.split(|&b| b == 0).next()?;
    let s = String::from_utf8_lossy(arg0).replace('\\', "/");
    let file = s.rsplit('/').next()?.to_string();
    file.to_ascii_lowercase().ends_with(".exe").then_some(file)
}
