//! Remote memory allocation on Linux by making one game thread run a
//! syscall (mmap/munmap) for us.
//!
//! Linux has no VirtualAllocEx. Instead, briefly:
//! 1. attach to one thread with PTRACE_SEIZE and stop it (PTRACE_INTERRUPT),
//! 2. save its registers,
//! 3. point it at an existing `syscall` instruction in libc with the syscall
//!    number/arguments in registers (orig_rax = -1 so the kernel doesn't try
//!    to "restart" whatever syscall the thread was blocked in),
//! 4. single-step that one instruction and read the result from rax,
//! 5. restore every register and detach. If the thread had been interrupted
//!    inside a syscall, the kernel restarts it as if nothing happened.
//!
//! The thread is stopped for well under a millisecond and no game code is
//! modified (the `syscall` instruction already exists in libc).

use crate::mem::Region;
use anyhow::{Result, anyhow, bail};
use std::fs;

const MAP_FIXED_NOREPLACE: i32 = 0x100000;

fn errno() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A thread of `pid` that isn't exiting (the main thread when possible).
fn pick_thread(pid: i32) -> Result<i32> {
    let mut tids: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))?.flatten().filter_map(|e| e.file_name().to_string_lossy().parse().ok()).collect();
    tids.sort_by_key(|&t| (t != pid, t));
    for t in tids {
        let stat = fs::read_to_string(format!("/proc/{pid}/task/{t}/stat")).unwrap_or_default();
        // state is the field after the ")" of the comm
        let state = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().next()).unwrap_or("?");
        if !matches!(state, "Z" | "X" | "x") {
            return Ok(t);
        }
    }
    bail!("no usable thread in pid {pid}")
}

/// Address of a `syscall` (0F 05) instruction in an executable libc/ld mapping.
fn find_syscall_insn(pid: i32, regions: &[Region]) -> Result<u64> {
    let mut cands: Vec<&Region> = regions.iter().filter(|r| r.readable && r.executable && !r.path.is_empty() && !r.path.starts_with('[')).collect();
    // Prefer libc, then the dynamic loader, then anything else.
    cands.sort_by_key(|r| if r.path.contains("libc.so") || r.path.contains("libc-") { 0 } else if r.path.contains("ld-linux") { 1 } else { 2 });
    use std::os::unix::fs::FileExt;
    let mem = fs::File::open(format!("/proc/{pid}/mem"))?;
    for r in cands.into_iter().take(8) {
        let len = (r.end - r.start).min(4 << 20) as usize;
        let mut buf = vec![0u8; len];
        if mem.read_exact_at(&mut buf, r.start).is_err() {
            continue;
        }
        if let Some(i) = buf.windows(2).position(|w| w == [0x0F, 0x05]) {
            return Ok(r.start + i as u64);
        }
    }
    bail!("no syscall instruction found in the game's libraries")
}

struct Seized(i32);

impl Drop for Seized {
    fn drop(&mut self) {
        unsafe { libc::ptrace(libc::PTRACE_DETACH, self.0, 0, 0) };
    }
}

fn wait_stop(tid: i32) -> Result<i32> {
    let mut status = 0;
    loop {
        let r = unsafe { libc::waitpid(tid, &mut status, libc::__WALL) };
        if r == -1 {
            let e = errno();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            bail!("waitpid: {e}");
        }
        if libc::WIFSTOPPED(status) {
            return Ok(status);
        }
        if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
            bail!("the game thread exited");
        }
    }
}

/// Run `syscall(nr, args...)` inside `pid` and return the raw result
/// (negative = -errno).
pub fn remote_syscall(pid: i32, regions: &[Region], nr: u64, args: [u64; 6]) -> Result<i64> {
    let insn = find_syscall_insn(pid, regions)?;
    let tid = pick_thread(pid)?;
    if unsafe { libc::ptrace(libc::PTRACE_SEIZE, tid, 0, 0) } == -1 {
        let e = errno();
        bail!("can't attach to the game thread ({e}){}", if e.raw_os_error() == Some(libc::EPERM) { " — another debugger attached, or ptrace not permitted" } else { "" });
    }
    let guard = Seized(tid);
    if unsafe { libc::ptrace(libc::PTRACE_INTERRUPT, tid, 0, 0) } == -1 {
        bail!("PTRACE_INTERRUPT: {}", errno());
    }
    let status = wait_stop(tid)?;
    // A real signal arrived instead of our interrupt: remember it, deliver on detach.
    let stop_sig = libc::WSTOPSIG(status);
    let pending = if stop_sig != libc::SIGTRAP && (status >> 16) == 0 { stop_sig } else { 0 };

    let mut saved: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    if unsafe { libc::ptrace(libc::PTRACE_GETREGS, tid, 0, &mut saved as *mut _) } == -1 {
        bail!("PTRACE_GETREGS: {}", errno());
    }
    let mut r = saved;
    r.rax = nr;
    r.rdi = args[0];
    r.rsi = args[1];
    r.rdx = args[2];
    r.r10 = args[3];
    r.r8 = args[4];
    r.r9 = args[5];
    r.rip = insn;
    r.orig_rax = u64::MAX;
    let restore = |tid: i32| unsafe { libc::ptrace(libc::PTRACE_SETREGS, tid, 0, &saved as *const _) };
    if unsafe { libc::ptrace(libc::PTRACE_SETREGS, tid, 0, &r as *const _) } == -1 {
        bail!("PTRACE_SETREGS: {}", errno());
    }
    let result = (|| -> Result<i64> {
        if unsafe { libc::ptrace(libc::PTRACE_SINGLESTEP, tid, 0, 0) } == -1 {
            bail!("PTRACE_SINGLESTEP: {}", errno());
        }
        wait_stop(tid)?;
        let mut after: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        if unsafe { libc::ptrace(libc::PTRACE_GETREGS, tid, 0, &mut after as *mut _) } == -1 {
            bail!("PTRACE_GETREGS: {}", errno());
        }
        if after.rip != insn + 2 {
            bail!("the injected syscall didn't run as expected (rip {:#x})", after.rip);
        }
        Ok(after.rax as i64)
    })();
    // Always put the thread back exactly as it was.
    if restore(tid) == -1 {
        crate::log!("inject: FAILED to restore registers of tid {tid}: {}", errno());
    }
    std::mem::forget(guard);
    unsafe { libc::ptrace(libc::PTRACE_DETACH, tid, 0, pending as libc::c_long) };
    result
}

/// Free gaps in the address space, closest to `near` first, as candidate
/// 64 KB-aligned start addresses for a `size`-byte mapping within ±2 GB.
fn candidates(regions: &[Region], size: u64, near: u64) -> Vec<u64> {
    const LIMIT: u64 = 0x7FF0_0000; // stay safely inside rel32 reach
    const ALIGN: u64 = 0x10000;
    let mut rs: Vec<(u64, u64)> = regions.iter().map(|r| (r.start, r.end)).collect();
    rs.sort();
    let lo_bound = near.saturating_sub(LIMIT).max(0x10000);
    let hi_bound = (near + LIMIT).min(0x7FFF_FFFF_0000);
    let mut gaps = Vec::new();
    let mut prev_end = lo_bound;
    for &(s, e) in rs.iter().chain(std::iter::once(&(hi_bound, hi_bound))) {
        if s > prev_end {
            gaps.push((prev_end, s.min(hi_bound)));
        }
        prev_end = prev_end.max(e);
        if prev_end >= hi_bound {
            break;
        }
    }
    let mut out: Vec<u64> = gaps
        .into_iter()
        .filter_map(|(s, e)| {
            let s = (s + ALIGN - 1) & !(ALIGN - 1);
            if e < s + size {
                return None;
            }
            // Closest aligned address to `near` inside [s, e-size].
            let max = (e - size) & !(ALIGN - 1);
            let want = (near & !(ALIGN - 1)).clamp(s, max.max(s));
            Some(want)
        })
        .collect();
    out.sort_by_key(|a| a.abs_diff(near));
    out.truncate(16);
    out
}

pub fn alloc_near(pid: i32, regions: &[Region], size: u64, near: Option<u64>) -> Result<u64> {
    let size = (size + 0xFFF) & !0xFFF;
    let prot = (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) as u64;
    let anon = (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64;
    let Some(near) = near else {
        let r = remote_syscall(pid, regions, libc::SYS_mmap as u64, [0, size, prot, anon, u64::MAX, 0])?;
        if r < 0 {
            bail!("mmap in game failed: {}", std::io::Error::from_raw_os_error(-r as i32));
        }
        return Ok(r as u64);
    };
    for addr in candidates(regions, size, near) {
        let r = remote_syscall(pid, regions, libc::SYS_mmap as u64, [addr, size, prot, anon | MAP_FIXED_NOREPLACE as u64, u64::MAX, 0])?;
        if r == addr as i64 {
            return Ok(addr);
        }
        if r >= 0 {
            // Old kernel ignored NOREPLACE and put it elsewhere: undo, try the next gap.
            let _ = remote_syscall(pid, regions, libc::SYS_munmap as u64, [r as u64, size, 0, 0, 0, 0]);
            continue;
        }
        if -r != libc::EEXIST as i64 {
            return Err(anyhow!("mmap in game failed: {}", std::io::Error::from_raw_os_error(-r as i32)));
        }
    }
    bail!("no free memory within 2 GB of {near:#X}")
}

pub fn free(pid: i32, regions: &[Region], addr: u64, size: u64) -> Result<()> {
    let size = (size + 0xFFF) & !0xFFF;
    let r = remote_syscall(pid, regions, libc::SYS_munmap as u64, [addr, size, 0, 0, 0, 0])?;
    if r < 0 {
        bail!("munmap in game failed: {}", std::io::Error::from_raw_os_error(-r as i32));
    }
    Ok(())
}
